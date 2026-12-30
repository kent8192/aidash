import { agentCopy } from "../agents/copy";
import { engineKindOf, engineObstacle } from "../agents/engine";
import { EngineMark, useEngineName } from "../agents/engine-mark";
import type { Agent } from "../api/types";
import { Loaded } from "../components/form";
import { Check, Group, Hint } from "../components/patterns";
import { localized, useCopy } from "../ui";
import { useWorkforce } from "./use-workforce";

const text = localized(
  {
    agents: "Participating Agents",
    hint: "Leave unselected to reuse the Agents from your previous Task. Selecting specific Agents restricts participation to only those chosen.",
  },
  {
    agents: "参加エージェント",
    hint: "未選択の場合は前回タスクと同じエージェントが参加します。個別に選択すると、選択したエージェントのみ参加できます。",
  },
);

/** Internal and External Agents side by side: a Task treats them alike. */
export function AgentPicker({
  chosen,
  choose,
}: {
  chosen: string[];
  choose: (change: (chosen: string[]) => string[]) => void;
}) {
  const copy = useCopy(text);
  const words = useCopy(agentCopy);
  const engineName = useEngineName();
  const { agents, models, supply } = useWorkforce();
  const row = ({ id, name, engine, model_id }: Agent) => {
    const kind = engineKindOf(engine);
    const obstacle = supply && engineObstacle(engine, supply);
    const model = models?.find((entry) => entry.id === model_id);
    return (
      <Check
        key={id}
        checked={chosen.includes(id)}
        disabled={!!obstacle && !chosen.includes(id)}
        onChange={({ target }) =>
          choose((known) =>
            target.checked
              ? [...known, id]
              : known.filter((entry) => entry !== id),
          )
        }
      >
        <span className="inline-flex max-w-full flex-wrap items-center gap-x-1.5">
          <EngineMark kind={kind} provider={model?.provider} />
          <span className="min-w-0 [overflow-wrap:anywhere]">{name}</span>
          <span className="text-xs text-faint">
            {obstacle
              ? words.obstacles[obstacle]
              : (model?.label ?? engineName(kind))}
          </span>
        </span>
      </Check>
    );
  };
  return (
    <Loaded query={agents}>
      {(all) =>
        all.length > 0 && (
          <Group legend={copy.agents}>
            <div className="grid max-h-52 gap-x-4 gap-y-1.5 overflow-y-auto sm:grid-cols-2">
              {all.map(row)}
            </div>
            <Hint>{copy.hint}</Hint>
          </Group>
        )
      }
    </Loaded>
  );
}
