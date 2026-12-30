import { useState } from "react";
import { pairClass } from "../components/patterns";
import { Input } from "../components/ui/input";
import { Field, localized, useCopy } from "../ui";
import {
  DEFAULT_CONCURRENCY,
  DEFAULT_PARTICIPANTS,
  MAX_PARTICIPANTS,
} from "./model";

const text = localized(
  {
    start: "Agents at the start",
    startHint:
      "They share the Task and decide among themselves who does what. Agents take turns when there are fewer of them than places.",
    most: "Agents at once, at the most",
    mostHint: `Up to ${MAX_PARTICIPANTS}. Agents that need help bring in more up to this number, as long as the Budgets allow it.`,
  },
  {
    start: "最初に参加するエージェントの数",
    startHint:
      "タスクを共有し、誰が何をするかはエージェント同士で決めます。登録済みのエージェントより多くすると、同じエージェントが複数参加します。",
    most: "同時に作業するエージェントの上限",
    mostHint: `最大 ${MAX_PARTICIPANTS} です。手が足りないと、エージェントがこの数まで仲間を増やします。費用は予算の範囲に収まります。`,
  },
);

/** How many Agents start on a Task, and how far they may scale out. */
export function ScaleFields() {
  const copy = useCopy(text);
  const [start, setStart] = useState(String(DEFAULT_PARTICIPANTS));
  const [most, setMost] = useState(String(DEFAULT_CONCURRENCY));
  return (
    <div className={pairClass}>
      <Field label={copy.start} hint={copy.startHint}>
        <Input
          name="participants"
          type="number"
          required
          min={1}
          max={MAX_PARTICIPANTS}
          value={start}
          onChange={({ target }) => {
            setStart(target.value);
            // Fewer at once than at the start cannot be, so the limit follows.
            if (Number(target.value) > Number(most)) setMost(target.value);
          }}
        />
      </Field>
      <Field label={copy.most} hint={copy.mostHint}>
        <Input
          name="concurrency"
          type="number"
          required
          min={Number(start) || 1}
          max={MAX_PARTICIPANTS}
          value={most}
          onChange={({ target }) => setMost(target.value)}
        />
      </Field>
    </div>
  );
}
