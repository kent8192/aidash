import { useQuery } from "@tanstack/react-query";
import { useState } from "react";
import { api } from "../api/client";
import { registry } from "../api/queries";
import type { Skill } from "../api/types";
import { Facts, Pre, type Fact } from "../components/patterns";
import { Actions, EditButton, RemoveButton } from "../registry/actions";
import { useTenant } from "../tenants/context";
import { useCopy } from "../ui";
import { agentCopy } from "./copy";
import { SkillDialog } from "./skill-dialog";

export const SkillDetails = ({ skill }: { skill: Skill }) => {
  const copy = useCopy(agentCopy);
  const { tenant, administers } = useTenant();
  const agents = useQuery(registry.agents(tenant.id)).data;
  const [editing, setEditing] = useState(false);
  const users = (agents ?? [])
    .filter(({ skill_ids }) => skill_ids.includes(skill.id))
    .map(({ name }) => name)
    .join(", ");
  const facts: Fact[] = [[copy.version, skill.version, true]];
  if (users) facts.push([copy.agents, users]);
  return (
    <>
      <Facts items={facts} />
      <Pre>{skill.instructions}</Pre>
      {administers && (
        <Actions>
          <EditButton name={skill.name} edit={() => setEditing(true)} />
          <RemoveButton
            name={skill.name}
            label={copy.removeSkill}
            kinds={["agents", "skills"]}
            remove={() => api.skills.remove(tenant.id, skill.id)}
          >
            <p>{copy.removeSkillBody}</p>
            {users && <p>{copy.removeSkillUsed(users)}</p>}
          </RemoveButton>
        </Actions>
      )}
      {editing && <SkillDialog skill={skill} close={() => setEditing(false)} />}
    </>
  );
};
