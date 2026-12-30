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
    start: "Initial Participants",
    startHint:
      "Participants start immediately and self-organize. If this exceeds distinct Agents, multiple Runs share the same Agent definition.",
    most: "Max concurrent Participants",
    mostHint: `Up to ${MAX_PARTICIPANTS}. Help requests can scale active Runs up to this cap within Budget limits.`,
  },
  {
    start: "開始時の参加者数",
    startHint:
      "タスク開始と同時に起動し自律協調します。登録エージェント数を上回る場合、同一エージェントが複数 Run で起動されます。",
    most: "最大同時実行数",
    mostHint: `上限 ${MAX_PARTICIPANTS}。協力要請（Help request）に応じて予算内でこの上限まで自動スケールします。`,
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
