import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { api } from "../api/client";
import { queries, registry } from "../api/queries";
import type { ConfiguratorStatus, Model } from "../api/types";
import { FormFooter, Loaded, onSubmit } from "../components/form";
import { Notice, Section } from "../components/patterns";
import { NativeSelect } from "../components/ui/native-select";
import { useTenant } from "../tenants/context";
import { usableModels } from "../tenants/model";
import { Field, localized, useCopy } from "../ui";

const text = localized(
  {
    title: "Tenant Configurator",
    body: "Which model answers in the Configurator. Changes apply from the next message.",
    model: "Model",
    automatic: "Automatic (best model of a connected account)",
    automaticHint:
      "Aidash asks the ChatGPT Plan first, then API keys (Anthropic, Google, OpenAI), then OpenRouter.",
    chosenHint:
      "Every answer is paid through this Model's Connection. Another account is used only after you approve it.",
    lent: (model: string) =>
      `The server operator provides ${model} for this Tenant and pays for it. It comes before the setting below.`,
    gone: "The Model set here can no longer be used. Pick another one.",
    save: "Save",
  },
  {
    title: "Tenant Configurator",
    body: "Configurator の応答に使うモデルです。変更は次のメッセージから反映されます。",
    model: "モデル",
    automatic: "自動（接続済みアカウントの最良のモデル）",
    automaticHint:
      "ChatGPT Plan、API キー（Anthropic・Google・OpenAI）、OpenRouter の順に使用します。",
    chosenHint:
      "応答の料金はこのモデルの接続から支払われます。別のアカウントに切り替わるのは、あなたが承認した場合だけです。",
    lent: (model) =>
      `サーバー運営者がこのテナントに ${model} を提供し、料金も負担しています。下の設定より優先されます。`,
    gone: "ここで指定したモデルは使用できなくなりました。別のモデルを選んでください。",
    save: "保存",
  },
);

/** What an administrator sets for the Configurator, where the operator does not pay. */
export const ConfiguratorModelSection = () => {
  const copy = useCopy(text);
  const { tenant } = useTenant();
  const status = useQuery(queries.configuratorStatus(tenant.id));
  const models = useQuery(registry.models(tenant.id));
  // Where the operator alone can pay, there is nothing to set.
  if (status.data?.accepts_accounts === false) return null;
  return (
    <Section title={copy.title} description={copy.body}>
      <Loaded query={status}>
        {(status) => (
          <Loaded query={models}>
            {(all) => (
              <ModelForm
                key={status.tenant_model_id}
                status={status}
                models={usableModels(tenant.kind, all)}
              />
            )}
          </Loaded>
        )}
      </Loaded>
    </Section>
  );
};

const ModelForm = ({
  status: { deployment_model, tenant_model_id },
  models,
}: {
  status: ConfiguratorStatus;
  models: Model[];
}) => {
  const copy = useCopy(text);
  const client = useQueryClient();
  const { tenant } = useTenant();
  const set = tenant_model_id ?? "";
  const [chosen, setChosen] = useState(set);
  const save = useMutation({
    mutationFn: () =>
      api.configurator.chooseModel(tenant.id, { model_id: chosen || null }),
    onSuccess: () =>
      client.invalidateQueries(queries.configuratorStatus(tenant.id)),
  });
  const gone = set !== "" && !models.some(({ id }) => id === set);
  return (
    <form
      className="grid min-w-0 gap-3"
      onSubmit={onSubmit(() => save.mutate())}
    >
      {deployment_model && <Notice>{copy.lent(deployment_model)}</Notice>}
      {gone && <Notice tone="warning">{copy.gone}</Notice>}
      <Field
        label={copy.model}
        hint={chosen ? copy.chosenHint : copy.automaticHint}
      >
        <NativeSelect
          value={chosen}
          onChange={(event) => setChosen(event.target.value)}
        >
          <option value="">{copy.automatic}</option>
          {gone && <option value={set}>{set}</option>}
          {models.map(({ id, label }) => (
            <option key={id} value={id}>
              {label}
            </option>
          ))}
        </NativeSelect>
      </Field>
      <FormFooter
        label={copy.save}
        pending={save.isPending}
        disabled={chosen === set}
        error={save.error}
      />
    </form>
  );
};
