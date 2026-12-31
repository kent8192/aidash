import { useMutation, useQueryClient } from "@tanstack/react-query";
import { api } from "../api/client";
import { refreshRegistry } from "../api/queries";
import type { Skill } from "../api/types";
import { FormFooter, onSubmit } from "../components/form";
import { formClass, Hint } from "../components/patterns";
import { Input } from "../components/ui/input";
import { Textarea } from "../components/ui/textarea";
import { useTenant } from "../tenants/context";
import { Field, Modal, useCopy } from "../ui";
import { agentCopy } from "./copy";

/** Instructions that an Agent reads when its work calls for them. */
export const SkillDialog = ({
  skill,
  close,
}: {
  /** The Skill to change; without one the dialog makes a new one. */
  skill?: Skill;
  close: () => void;
}) => {
  const copy = useCopy(agentCopy);
  const client = useQueryClient();
  const { tenant } = useTenant();
  const save = useMutation({
    mutationFn: (form: FormData) => {
      const value = (name: string) => String(form.get(name)).trim();
      const body = {
        name: value("name"),
        description: value("description"),
        instructions: value("instructions"),
      };
      return skill
        ? api.skills.update(tenant.id, skill.id, body)
        : api.skills.create(tenant.id, body);
    },
    onSuccess: async () => {
      close();
      await refreshRegistry(client, tenant.id, "skills");
    },
  });
  return (
    <Modal
      title={skill ? copy.editTitle(skill.name) : copy.newSkill}
      close={close}
      wide
    >
      <form
        className={formClass}
        onSubmit={onSubmit((form) => save.mutate(form))}
      >
        {skill && <Hint>{copy.versions}</Hint>}
        <Field label={copy.name} hint={copy.skillNameHint}>
          <Input
            name="name"
            required
            maxLength={64}
            pattern="[a-z0-9]+(-[a-z0-9]+)*"
            title={copy.skillNameHint}
            autoComplete="off"
            spellCheck={false}
            className="font-mono"
            defaultValue={skill?.name}
          />
        </Field>
        <Field label={copy.skillDescription} hint={copy.skillDescriptionHint}>
          <Textarea
            name="description"
            required
            rows={2}
            maxLength={1024}
            defaultValue={skill?.description}
          />
        </Field>
        <Field label={copy.skillInstructions}>
          <Textarea
            name="instructions"
            required
            rows={12}
            defaultValue={skill?.instructions}
          />
        </Field>
        <FormFooter
          label={skill ? copy.save : copy.createSkill}
          pending={save.isPending}
          error={save.error}
          cancel={close}
        />
      </form>
    </Modal>
  );
};
