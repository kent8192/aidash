import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { api } from "../api/client";
import { refreshRegistry, registry } from "../api/queries";
import { FormFooter, Loaded, onSubmit } from "../components/form";
import { formClass } from "../components/patterns";
import { Input } from "../components/ui/input";
import { NativeSelect } from "../components/ui/native-select";
import { useTenant } from "../tenants/context";
import { Field, localized, Modal, useCopy } from "../ui";
import { NAME_MAX, newModel, workingConnections } from "./model";
import { usePlanOffer } from "./use-plan-offer";

const text = localized(
  {
    title: "Add a Model",
    label: "Name",
    slug: "Model ID",
    slugHint: "As the provider writes it, such as openai/gpt-6.3.",
    source: "Paid through",
    choose: "Choose…",
    plan: "Your ChatGPT Plan",
    add: "Add Model",
  },
  {
    title: "モデルを追加",
    label: "名前",
    slug: "モデル ID",
    slugHint: "提供元の表記どおりに書きます。例: openai/gpt-6.3",
    source: "支払いに使う接続",
    choose: "選択してください",
    plan: "あなたの ChatGPT Plan",
    add: "モデルを追加",
  },
);
const PLAN = "chatgpt_plan";

/** Which model of a provider, and what people call it. `newModel` reads it. */
export function ModelFields() {
  const copy = useCopy(text);
  return (
    <>
      <Field label={copy.slug} hint={copy.slugHint}>
        <Input
          name="slug"
          required
          autoComplete="off"
          spellCheck={false}
          className="font-mono"
        />
      </Field>
      <Field label={copy.label}>
        <Input name="label" required maxLength={NAME_MAX} autoComplete="off" />
      </Field>
    </>
  );
}

/** Makes a model of one Connection available to the Tenant's Agents. */
export function ModelDialog({ close }: { close: () => void }) {
  const copy = useCopy(text);
  const client = useQueryClient();
  const { tenant } = useTenant();
  const plan = usePlanOffer();
  const connections = useQuery(registry.connections(tenant.id));
  const add = useMutation({
    mutationFn: (form: FormData) => {
      const source = String(form.get("source"));
      return api.models.create(
        tenant.id,
        newModel(
          form,
          source === PLAN
            ? { kind: PLAN }
            : { kind: "connection", connection_id: source },
        ),
      );
    },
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
              <NativeSelect name="source" required defaultValue="">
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
        <ModelFields />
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
}
