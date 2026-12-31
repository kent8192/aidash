import { useQuery } from "@tanstack/react-query";
import { useState } from "react";
import { api } from "../api/client";
import { registry } from "../api/queries";
import type { Agent } from "../api/types";
import { Facts, Pre, type Fact } from "../components/patterns";
import { nameIn } from "../format";
import { Actions, EditButton, RemoveButton } from "../registry/actions";
import { useTenant } from "../tenants/context";
import { useCopy } from "../ui";
import { AgentDialog } from "./agent-dialog";
import { agentCopy } from "./copy";
import { engineKindOf } from "./engine";
import { useEngineName } from "./engine-mark";

/** Everything about one Agent, the same whichever engine it runs on. */
export const AgentDetails = ({ agent }: { agent: Agent }) => {
  const copy = useCopy(agentCopy);
  const engineName = useEngineName();
  const { tenant, administers } = useTenant();
  const models = useQuery(registry.models(tenant.id)).data;
  const connections = useQuery(registry.connections(tenant.id)).data;
  const skills = useQuery(registry.skills(tenant.id)).data;
  const plugins = useQuery(registry.plugins(tenant.id)).data;
  const [editing, setEditing] = useState(false);
  const { engine } = agent;
  const facts: Fact[] = [
    [copy.engine, engineName(engineKindOf(engine))],
    engine.kind === "internal_model"
      ? [
          copy.model,
          nameIn(models, engine.model_id, ({ label }) => label, copy.unknown),
        ]
      : [copy.model, engine.model ?? copy.harnessChooses, !!engine.model],
  ];
  if (engine.kind === "external_acp")
    facts.push([
      copy.payer,
      engine.connection_id === null
        ? copy.ownSignIn
        : nameIn(
            connections,
            engine.connection_id,
            ({ name }) => name,
            copy.unknown,
          ),
    ]);
  facts.push([copy.version, agent.version, true]);
  if (agent.skill_ids.length > 0)
    facts.push([
      copy.skills,
      agent.skill_ids
        .map((id) => nameIn(skills, id, ({ name }) => name, copy.unknown))
        .join(", "),
    ]);
  if (agent.plugin_ids.length > 0)
    facts.push([
      copy.plugins,
      agent.plugin_ids
        .map((id) =>
          nameIn(plugins, id, (plugin) => plugin.package.name, copy.unknown),
        )
        .join(", "),
    ]);
  if (agent.removed_default_tools.length > 0)
    facts.push([copy.without, agent.removed_default_tools.join(", "), true]);
  return (
    <>
      <Facts items={facts} />
      <Pre>{agent.instructions}</Pre>
      {administers && (
        <Actions>
          <EditButton name={agent.name} edit={() => setEditing(true)} />
          <RemoveButton
            name={agent.name}
            label={copy.removeAgent}
            kinds={["agents"]}
            remove={() => api.agents.remove(tenant.id, agent.id)}
          >
            <p>{copy.removeAgentBody}</p>
          </RemoveButton>
        </Actions>
      )}
      {editing && <AgentDialog agent={agent} close={() => setEditing(false)} />}
    </>
  );
};
