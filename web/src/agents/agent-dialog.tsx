import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { DefaultTools, removedDefaults } from "../agent-bindings";
import { api } from "../api/client";
import { queries } from "../api/queries";
import { FormFooter, Loaded, onSubmit } from "../components/form";
import {
  Check,
  Disclosure,
  formClass,
  Group,
  Hint,
  Notice,
  pairClass,
} from "../components/patterns";
import { Input } from "../components/ui/input";
import { NativeSelect } from "../components/ui/native-select";
import { Textarea } from "../components/ui/textarea";
import { Field, localized, Modal, useCopy } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { usableModels } from "../workspaces/model";

const text = localized(
  {
    title: "New Agent",
    name: "Name",
    model: "Model",
    choose: "Choose…",
    noModel: "Add a model before you create an Agent.",
    toModels: "Open Connections and models",
    description: "What it is good at",
    descriptionHint:
      "Other Agents read this when they look for help. It gives no authority over them.",
    instructions: "Instructions",
    instructionsHint:
      "How it should work. It chooses its own part of each Task, so describe skill and style, not a fixed job.",
    skills: "Skills",
    noSkills: "This Workspace has no Skills yet.",
    plugins: "Plugins",
    noPlugins: "No Plugin is enabled in this Workspace.",
    tools: "Default tools",
    create: "Create Agent",
  },
  {
    title: "新しいエージェント",
    name: "名前",
    model: "モデル",
    choose: "選択してください",
    noModel: "エージェントを作る前に、モデルを追加してください。",
    toModels: "接続とモデルを開く",
    description: "得意なこと",
    descriptionHint:
      "ほかのエージェントが協力相手を探すときに読みます。相手に指示する権限は生まれません。",
    instructions: "指示",
    instructionsHint:
      "作業の進め方を書きます。各タスクで何を受け持つかは自分で決めるので、固定の担当ではなく、技能や進め方を書いてください。",
    skills: "スキル",
    noSkills: "このワークスペースにはまだスキルがありません。",
    plugins: "プラグイン",
    noPlugins: "このワークスペースで有効なプラグインはありません。",
    tools: "既定のツール",
    create: "エージェントを作成",
  },
);

/** One more peer that Tasks of the Workspace can bring in. */
export function AgentDialog({ close }: { close: () => void }) {
  const copy = useCopy(text);
  const client = useQueryClient();
  const { workspace } = useWorkspace();
  const models = useQuery(queries.models(workspace.id));
  const usable = usableModels(workspace, models.data ?? []);
  const skills = useQuery(queries.skills(workspace.id));
  const plugins = useQuery(queries.plugins(workspace.id));
  const create = useMutation({
    mutationFn: (form: FormData) => {
      const value = (name: string) => String(form.get(name)).trim();
      return api.agents.create(workspace.id, {
        name: value("name"),
        description: value("description"),
        instructions: value("instructions"),
        model_id: value("model"),
        skill_ids: form.getAll("skills").map(String),
        plugin_ids: form.getAll("plugins").map(String),
        removed_default_tools: removedDefaults(form),
      });
    },
    onSuccess: async () => {
      close();
      await client.invalidateQueries(queries.agents(workspace.id));
    },
  });
  return (
    <Modal title={copy.title} close={close} wide>
      <form
        className={formClass}
        onSubmit={onSubmit((form) => create.mutate(form))}
      >
        {models.data && usable.length === 0 && (
          <Notice tone="warning">
            {copy.noModel}{" "}
            <Link
              to="/w/$ws/connections"
              params={{ ws: workspace.id }}
              className="underline underline-offset-2"
            >
              {copy.toModels}
            </Link>
          </Notice>
        )}
        <div className={pairClass}>
          <Field label={copy.name}>
            <Input name="name" required maxLength={80} autoComplete="off" />
          </Field>
          <Loaded query={models}>
            {() => (
              <Field label={copy.model}>
                <NativeSelect name="model" required defaultValue="">
                  <option value="">{copy.choose}</option>
                  {usable.map((model) => (
                    <option key={model.id} value={model.id}>
                      {model.label}
                    </option>
                  ))}
                </NativeSelect>
              </Field>
            )}
          </Loaded>
        </div>
        <Field label={copy.description} hint={copy.descriptionHint}>
          <Input
            name="description"
            required
            maxLength={500}
            autoComplete="off"
          />
        </Field>
        <Field label={copy.instructions} hint={copy.instructionsHint}>
          <Textarea name="instructions" required rows={7} />
        </Field>
        <Group legend={copy.skills}>
          <Loaded query={skills}>
            {(all) =>
              all.length === 0 ? (
                <Hint>{copy.noSkills}</Hint>
              ) : (
                <div className="grid gap-2 sm:grid-cols-2">
                  {all.map((skill) => (
                    <Check key={skill.id} name="skills" value={skill.id}>
                      {skill.name}
                    </Check>
                  ))}
                </div>
              )
            }
          </Loaded>
        </Group>
        <Group legend={copy.plugins}>
          <Loaded query={plugins}>
            {(all) => {
              const enabled = all.filter((plugin) => plugin.enabled);
              if (enabled.length === 0) return <Hint>{copy.noPlugins}</Hint>;
              return (
                <div className="grid gap-2 sm:grid-cols-2">
                  {enabled.map((plugin) => (
                    <Check key={plugin.id} name="plugins" value={plugin.id}>
                      {plugin.package.name}{" "}
                      <span className="font-mono text-[11px] text-faint">
                        {plugin.package.version}
                      </span>
                    </Check>
                  ))}
                </div>
              );
            }}
          </Loaded>
        </Group>
        <Disclosure summary={copy.tools}>
          <DefaultTools />
        </Disclosure>
        <FormFooter
          label={copy.create}
          pending={create.isPending}
          disabled={usable.length === 0}
          error={create.error}
          cancel={close}
        />
      </form>
    </Modal>
  );
}
