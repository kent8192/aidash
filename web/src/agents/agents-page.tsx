import { useQuery } from "@tanstack/react-query";
import { Bot, Plus, Sparkles } from "lucide-react";
import { useState } from "react";
import { queries } from "../api/queries";
import type { Agent } from "../api/types";
import { Loaded } from "../components/form";
import {
  Disclosure,
  EmptyState,
  Facts,
  MainColumn,
  Pre,
  RowList,
  ScreenHeader,
  Section,
  type Fact,
} from "../components/patterns";
import { Button } from "../components/ui/button";
import { nameIn } from "../format";
import { localized, useCopy } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { AgentDialog } from "./agent-dialog";
import { SkillDialog } from "./skill-dialog";

const text = localized(
  {
    title: "Agents and Skills",
    agents: "Agents",
    agentsBody:
      "Every Agent is a peer. None of them leads a Task or hands out its work.",
    addAgent: "New Agent",
    noAgents: "No Agents yet",
    noAgentsBody: "Create one, so that Tasks have someone to do the work.",
    skills: "Skills",
    skillsBody:
      "An Agent reads a Skill when its work calls for it. Skills work with or without a Plugin.",
    addSkill: "New Skill",
    noSkills: "No Skills yet",
    noSkillsBody: "Write down a way of working that several Agents can use.",
    details: "Instructions and tools",
    model: "Model",
    version: "Version",
    plugins: "Plugins",
    without: "Without",
    unknown: "Not available any more",
  },
  {
    title: "エージェントとスキル",
    agents: "エージェント",
    agentsBody:
      "エージェントはみな対等です。タスクを率いたり、作業を割り振ったりする役はありません。",
    addAgent: "新しいエージェント",
    noAgents: "エージェントはまだありません",
    noAgentsBody: "作成すると、タスクに取り組めるようになります。",
    skills: "スキル",
    skillsBody:
      "エージェントは、作業に必要なときだけスキルを読みます。プラグインがなくても使えます。",
    addSkill: "新しいスキル",
    noSkills: "スキルはまだありません",
    noSkillsBody: "複数のエージェントで使い回せる手順を書いておけます。",
    details: "指示とツール",
    model: "モデル",
    version: "版",
    plugins: "プラグイン",
    without: "外したツール",
    unknown: "現在は利用できません",
  },
);

export function AgentsPage() {
  const copy = useCopy(text);
  const { workspace } = useWorkspace();
  const agents = useQuery(queries.agents(workspace.id));
  const skills = useQuery(queries.skills(workspace.id));
  const [dialog, setDialog] = useState<"agent" | "skill">();
  const close = () => setDialog(undefined);
  const add = (kind: "agent" | "skill", label: string) => (
    <Button
      type="button"
      variant="outline"
      size="sm"
      onClick={() => setDialog(kind)}
    >
      <Plus aria-hidden />
      {label}
    </Button>
  );
  return (
    <>
      <ScreenHeader title={copy.title} />
      <MainColumn>
        <Section
          title={copy.agents}
          description={copy.agentsBody}
          action={add("agent", copy.addAgent)}
        >
          <Loaded query={agents}>
            {(all) =>
              all.length === 0 ? (
                <EmptyState icon={<Bot />} title={copy.noAgents}>
                  {copy.noAgentsBody}
                </EmptyState>
              ) : (
                <RowList>
                  {all.map((agent) => (
                    <AgentRow key={agent.id} agent={agent} />
                  ))}
                </RowList>
              )
            }
          </Loaded>
        </Section>
        <Section
          title={copy.skills}
          description={copy.skillsBody}
          action={add("skill", copy.addSkill)}
        >
          <Loaded query={skills}>
            {(all) =>
              all.length === 0 ? (
                <EmptyState icon={<Sparkles />} title={copy.noSkills}>
                  {copy.noSkillsBody}
                </EmptyState>
              ) : (
                <RowList>
                  {all.map((skill) => (
                    <div key={skill.id} className="grid gap-0.5 py-2.5">
                      <h3 className="font-mono text-xs font-medium">
                        {skill.name}{" "}
                        <span className="font-normal text-faint">
                          {skill.version}
                        </span>
                      </h3>
                      <p className="text-xs text-muted-foreground [overflow-wrap:anywhere]">
                        {skill.description}
                      </p>
                    </div>
                  ))}
                </RowList>
              )
            }
          </Loaded>
        </Section>
      </MainColumn>
      {dialog === "agent" && <AgentDialog close={close} />}
      {dialog === "skill" && <SkillDialog close={close} />}
    </>
  );
}

function AgentRow({ agent }: { agent: Agent }) {
  const copy = useCopy(text);
  const { workspace } = useWorkspace();
  const models = useQuery(queries.models(workspace.id)).data;
  const skills = useQuery(queries.skills(workspace.id)).data;
  const plugins = useQuery(queries.plugins(workspace.id)).data;
  const facts: Fact[] = [
    [
      copy.model,
      nameIn(models, agent.model_id, ({ label }) => label, copy.unknown),
    ],
    [copy.version, agent.version, true],
  ];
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
    <div className="grid gap-1 py-2.5">
      <h3 className="text-[13px] font-medium">{agent.name}</h3>
      <p className="text-xs text-muted-foreground [overflow-wrap:anywhere]">
        {agent.description}
      </p>
      <Disclosure summary={copy.details}>
        <Facts items={facts} />
        <Pre>{agent.instructions}</Pre>
      </Disclosure>
    </div>
  );
}
