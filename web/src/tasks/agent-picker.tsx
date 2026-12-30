import { agentCopy } from "../agents/copy";
import { engineKindOf, engineObstacle } from "../agents/engine";
import { EngineMark, useEngineName } from "../agents/engine-mark";
import type { Agent } from "../api/types";
import { Loaded } from "../components/form";
import { Check, Group, Hint } from "../components/patterns";
import { Button } from "../components/ui/button";
import { localized, useCopy } from "../ui";
import { useWorkforce } from "./use-workforce";

const text = localized(
  {
    agents: "Participating Agents",
    selectAll: "Select all",
    clear: "Clear selection",
    hint: "Leave unselected to allow all runnable Agents to participate. Select specific Agents to restrict participation to only those chosen.",
  },
  {
    agents: "参加エージェント",
    selectAll: "すべて選択",
    clear: "選択解除",
    hint: "未選択の場合は利用可能なすべてのエージェントが参加します。個別に選択すると、選択したエージェントのみが参加します。",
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
  const runnable = (all: Agent[]) =>
    supply
      ? all.filter(({ engine }) => engineObstacle(engine, supply) === null)
      : [];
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
            <div className="flex flex-wrap items-center gap-2">
              <Button
                type="button"
                size="sm"
                variant="outline"
                disabled={runnable(all).length === 0}
                onClick={() => choose(() => runnable(all).map(({ id }) => id))}
              >
                {copy.selectAll}
              </Button>
              {chosen.length > 0 && (
                <Button
                  type="button"
                  size="sm"
                  variant="ghost"
                  onClick={() => choose(() => [])}
                >
                  {copy.clear}
                </Button>
              )}
            </div>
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
