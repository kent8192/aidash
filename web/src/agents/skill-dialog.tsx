import { useMutation, useQueryClient } from "@tanstack/react-query";
import { api } from "../api/client";
import { queries } from "../api/queries";
import { FormFooter, onSubmit } from "../components/form";
import { formClass } from "../components/patterns";
import { Input } from "../components/ui/input";
import { Textarea } from "../components/ui/textarea";
import { Field, localized, Modal, useCopy } from "../ui";
import { useWorkspace } from "../workspaces/context";

const text = localized(
  {
    title: "New Skill",
    name: "Name",
    nameHint: "Lowercase letters, digits and single hyphens.",
    description: "When to use it",
    descriptionHint: "An Agent reads only this until the Skill fits its work.",
    instructions: "Instructions",
    create: "Create Skill",
  },
  {
    title: "新しいスキル",
    name: "名前",
    nameHint: "半角の英小文字・数字と、単語をつなぐハイフンが使えます。",
    description: "使いどころ",
    descriptionHint:
      "エージェントは、作業に合うスキルを選ぶまで、この説明だけを読みます。",
    instructions: "手順",
    create: "スキルを作成",
  },
);

/** Instructions that an Agent reads when its work calls for them. */
export function SkillDialog({ close }: { close: () => void }) {
  const copy = useCopy(text);
  const client = useQueryClient();
  const { workspace } = useWorkspace();
  const create = useMutation({
    mutationFn: (form: FormData) => {
      const value = (name: string) => String(form.get(name)).trim();
      return api.skills.create(workspace.id, {
        name: value("name"),
        description: value("description"),
        instructions: value("instructions"),
      });
    },
    onSuccess: async () => {
      close();
      await client.invalidateQueries(queries.skills(workspace.id));
    },
  });
  return (
    <Modal title={copy.title} close={close} wide>
      <form
        className={formClass}
        onSubmit={onSubmit((form) => create.mutate(form))}
      >
        <Field label={copy.name} hint={copy.nameHint}>
          <Input
            name="name"
            required
            maxLength={64}
            pattern="[a-z0-9]+(-[a-z0-9]+)*"
            title={copy.nameHint}
            autoComplete="off"
            spellCheck={false}
            className="font-mono"
          />
        </Field>
        <Field label={copy.description} hint={copy.descriptionHint}>
          <Textarea name="description" required rows={2} maxLength={1024} />
        </Field>
        <Field label={copy.instructions}>
          <Textarea name="instructions" required rows={12} />
        </Field>
        <FormFooter
          label={copy.create}
          pending={create.isPending}
          error={create.error}
          cancel={close}
        />
      </form>
    </Modal>
  );
}
