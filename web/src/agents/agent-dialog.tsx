import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { DefaultTools, removedDefaults } from "../agent-bindings";
import { api } from "../api/client";
import { refreshRegistry, registry } from "../api/queries";
import { BaseImageField } from "./base-image";
import type { Agent, AgentEngine, BaseImage } from "../api/types";
import { FormFooter, Loaded, onSubmit } from "../components/form";
import {
  Check,
  Disclosure,
  formClass,
  Group,
  Hint,
} from "../components/patterns";
import { Input } from "../components/ui/input";
import { Textarea } from "../components/ui/textarea";
import { useTenant } from "../tenants/context";
import { usesPersonalSignIn } from "../tenants/model";
import { Field, Modal, useCopy } from "../ui";
import { agentCopy } from "./copy";
import { engineOf } from "./engine";
import { engineDraft, EngineFields } from "./engine-fields";

/**
 * One more peer for the Workspaces of a Tenant, or the next version of one.
 * An Agent on an internal Model and one on an External Agent are made alike.
 */
export const AgentDialog = ({
  agent,
  close,
}: {
  /** The Agent to change; without one the dialog makes a new one. */
  agent?: Agent;
  close: () => void;
}) => {
  const copy = useCopy(agentCopy);
  const client = useQueryClient();
  const { tenant } = useTenant();
  const skills = useQuery(registry.skills(tenant.id));
  const plugins = useQuery(registry.plugins(tenant.id));
  const images = useQuery(registry.images(tenant.id));
  const customImageNames = Array.from(
    new Set(
      (images.data?.images ?? [])
        .filter((img) => img.removed_at === null && img.status === "ready")
        .map((img) => img.name),
    ),
  ).sort();
  const [draft, setDraft] = useState(() => engineDraft(agent?.engine));
  const engine = engineOf(draft.kind, draft);
  // Its own sign-in pays for nothing outside a Personal Tenant.
  const unpaid =
    engine?.kind === "external_acp" &&
    engine.connection_id === null &&
    !usesPersonalSignIn(tenant.kind);
  const save = useMutation({
    mutationFn: ({ form, on }: { form: FormData; on: AgentEngine }) => {
      const value = (name: string) => String(form.get(name)).trim();
      const rawImage = form.has("base_image") ? value("base_image") : undefined;
      const body = {
        name: value("name"),
        description: value("description"),
        instructions: value("instructions"),
        engine: on,
        ...(rawImage !== undefined && {
          base_image: rawImage === "" ? null : (rawImage as BaseImage),
        }),
        skill_ids: form.getAll("skills").map(String),
        plugin_ids: form.getAll("plugins").map(String),
        removed_default_tools: removedDefaults(form),
      };
      return agent
        ? api.agents.update(tenant.id, agent.id, body)
        : api.agents.create(tenant.id, body);
    },
    onSuccess: async () => {
      close();
      await refreshRegistry(client, tenant.id, "agents");
    },
  });
  return (
    <Modal
      title={agent ? copy.editTitle(agent.name) : copy.newAgent}
      close={close}
      wide
    >
      <form
        className={formClass}
        onSubmit={onSubmit((form) => {
          if (engine) save.mutate({ form, on: engine });
        })}
      >
        {agent && <Hint>{copy.versions}</Hint>}
        <Field label={copy.name}>
          <Input
            name="name"
            required
            maxLength={80}
            autoComplete="off"
            defaultValue={agent?.name}
          />
        </Field>
        <EngineFields draft={draft} setDraft={setDraft} />
        <BaseImageField
          value={agent?.base_image}
          customNames={customImageNames}
        />
        <Field label={copy.description} hint={copy.descriptionHint}>
          <Input
            name="description"
            required
            maxLength={500}
            autoComplete="off"
            defaultValue={agent?.description}
          />
        </Field>
        <Field label={copy.instructions} hint={copy.instructionsHint}>
          <Textarea
            name="instructions"
            required
            rows={7}
            defaultValue={agent?.instructions}
          />
        </Field>
        <Group legend={copy.skills}>
          <Loaded query={skills}>
            {(all) =>
              all.length === 0 ? (
                <Hint>{copy.noSkillsHere}</Hint>
              ) : (
                <div className="grid gap-2 sm:grid-cols-2">
                  {all.map((skill) => (
                    <Check
                      key={skill.id}
                      name="skills"
                      value={skill.id}
                      defaultChecked={agent?.skill_ids.includes(skill.id)}
                    >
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
              const shown = all.filter(
                ({ id, enabled }) => enabled || agent?.plugin_ids.includes(id),
              );
              if (shown.length === 0) return <Hint>{copy.noPlugins}</Hint>;
              return (
                <div className="grid gap-2 sm:grid-cols-2">
                  {shown.map((plugin) => (
                    <Check
                      key={plugin.id}
                      name="plugins"
                      value={plugin.id}
                      defaultChecked={agent?.plugin_ids.includes(plugin.id)}
                    >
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
          <DefaultTools removed={agent?.removed_default_tools} />
        </Disclosure>
        <FormFooter
          label={agent ? copy.save : copy.create}
          pending={save.isPending}
          disabled={!engine || unpaid || skills.isPending || plugins.isPending}
          error={save.error}
          cancel={close}
        />
      </form>
    </Modal>
  );
};
