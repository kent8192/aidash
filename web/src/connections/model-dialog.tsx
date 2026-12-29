import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { api } from "../api/client";
import { queries } from "../api/queries";
import type { Model } from "../api/types";
import { FormFooter, Loaded, onSubmit } from "../components/form";
import { formClass } from "../components/patterns";
import { Input } from "../components/ui/input";
import { NativeSelect } from "../components/ui/native-select";
import { Field, localized, Modal, useCopy } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { offersPlanConnection } from "../workspaces/model";
import { LABEL_MAX, workingConnections } from "./model";

const text = localized(
  {
    title: "Add a model",
    label: "Name",
    slug: "Model ID",
    slugHint: "As the provider writes it, such as openai/gpt-6.3.",
    source: "Paid through",
    choose: "Choose…",
    plan: "Your ChatGPT Plan",
    add: "Add model",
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

/** Makes a model of one Connection available to the Workspace's Agents. */
export function ModelDialog({ close }: { close: () => void }) {
  const copy = useCopy(text);
  const client = useQueryClient();
  const { workspace, identity } = useWorkspace();
  const connections = useQuery(queries.connections(workspace.id));
  const add = useMutation({
    mutationFn: (form: FormData) => {
      const source = String(form.get("source"));
      return api.models.create(workspace.id, {
        label: String(form.get("label")).trim(),
        slug: String(form.get("slug")).trim(),
        source: (source === PLAN
          ? { kind: PLAN }
          : {
              kind: "connection",
              connection_id: source,
            }) satisfies Model["source"],
      });
    },
    onSuccess: async () => {
      close();
      await client.invalidateQueries(queries.models(workspace.id));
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
                {offersPlanConnection(workspace, identity) && (
                  <option value={PLAN}>{copy.plan}</option>
                )}
                {workingConnections(all).map((connection) => (
                  <option key={connection.id} value={connection.id}>
                    {connection.label}
                  </option>
                ))}
              </NativeSelect>
            </Field>
          )}
        </Loaded>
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
          <Input
            name="label"
            required
            maxLength={LABEL_MAX}
            autoComplete="off"
          />
        </Field>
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
