import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { api } from "../api/client";
import { queries } from "../api/queries";
import type { DutyDefinition } from "../api/types";
import timeZoneList from "../collaboration/setting-time-zones.txt?raw";
import { CreditsField } from "../components/credits-field";
import { FormFooter, Loaded, onSubmit } from "../components/form";
import { JsonField } from "../components/json-field";
import {
  Check,
  formClass,
  Group,
  Hint,
  Notice,
  pairClass,
} from "../components/patterns";
import { Input } from "../components/ui/input";
import { NativeSelect } from "../components/ui/native-select";
import { Textarea } from "../components/ui/textarea";
import { workingConnections } from "../connections/model";
import { parseJsonObject } from "../json";
import { scriptLabel } from "../scripts/model";
import { DEFAULT_PARTICIPANTS, MAX_PARTICIPANTS } from "../tasks/model";
import { Field, localized, Modal, useCopy } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { dutyWords } from "./copy";
import {
  bringsEvents,
  GOAL_MAX,
  MAX_GAP_SECONDS,
  MIN_POLL_SECONDS,
  newDuty,
  TITLE_MAX,
  TOPIC_MAX,
  type TriggerChoice,
} from "./model";

const text = localized(
  {
    title: "New Duty",
    help: "It is saved as a draft. It does nothing until you check it and enable it.",
    name: "Title",
    goalHint:
      "Each Task it starts gets this text as its Goal. The event only adds input; it cannot change the Goal.",
    input: "Input (JSON)",
    inputHint:
      "Every Task it starts gets this as input too, such as fixed settings.",
    trigger: "What makes it act",
    expression: "Times (cron)",
    expressionHint:
      "Minute, hour, day, month and weekday. 0 9 * * 1-5 is 9:00 on weekdays.",
    zone: "Time zone",
    every: "Every",
    unit: "Unit",
    minutes: "minutes",
    hours: "hours",
    days: "days",
    topic: "Event name",
    topicHint: "The exact name the event is sent under.",
    webhook:
      "You get the address of the webhook once the Duty is saved, and the secret that signs its requests when you enable it.",
    script: "Script that looks for events",
    scriptHint:
      "It gets the last cursor and returns new events with the next cursor.",
    readsHint:
      "The Script looks for events here, so it has to be allowed to call this Connection.",
    noConnections:
      "No Connection of this Workspace works, so there is nothing to read.",
    events: "Events it acts on",
    filterHint:
      "Optional. A Script that returns true for the events that should start a Task.",
    choose: "Choose…",
    noFilter: "No filter",
    noScripts: "There are no Scripts yet. Write one under Scripts first.",
    coalesceHint:
      "Only for updates where the latest value replaces earlier ones. The history keeps every event.",
    limitHint: "Optional. The Workspace Budget applies in any case.",
    save: "Save draft",
  },
  {
    title: "新しい職務",
    help: "まず下書きとして保存します。内容を確かめて有効にするまで、何も実行しません。",
    name: "タイトル",
    goalHint:
      "始まるタスクのゴールになります。イベントの内容は入力として渡されるだけで、ゴールは変わりません。",
    input: "入力（JSON）",
    inputHint:
      "固定の設定など、始まるすべてのタスクに入力として渡す値を書けます。",
    trigger: "きっかけ",
    expression: "時刻（cron 形式）",
    expressionHint:
      "分・時・日・月・曜日の順に書きます。0 9 * * 1-5 は平日の 9 時です。",
    zone: "タイムゾーン",
    every: "間隔",
    unit: "単位",
    minutes: "分",
    hours: "時間",
    days: "日",
    topic: "イベント名",
    topicHint: "送信側が付ける名前と同じものを書きます。",
    webhook:
      "Webhook の URL は保存したときに、リクエストの署名に使う秘密の値は有効にしたときに発行されます。",
    script: "イベントを探すスクリプト",
    scriptHint:
      "前回のカーソルを受け取り、新しいイベントと次のカーソルを返すスクリプトです。",
    readsHint:
      "スクリプトがイベントを探す先です。スクリプトの側でも、この接続の呼び出しを許可しておく必要があります。",
    noConnections:
      "このワークスペースには使える接続がないため、読み取る対象がありません。",
    events: "対象のイベント",
    filterHint:
      "省略できます。タスクを始めるイベントに true を返すスクリプトを選びます。",
    choose: "選択してください",
    noFilter: "選別しない",
    noScripts:
      "スクリプトがまだありません。先にスクリプトの画面で作成してください。",
    coalesceHint:
      "最新の値だけが意味を持つ更新通知に使います。履歴には、すべてのイベントが残ります。",
    limitHint: "省略できます。ワークスペースの予算は必ず適用されます。",
    save: "下書きを保存",
  },
);

const zones = timeZoneList.trim().split("\n");
const units = [
  ["minutes", 60],
  ["hours", 3_600],
  ["days", 86_400],
] as const;

/** Drafts a Duty; the person who saves it is its Requester. */
export function DutyDialog({ close }: { close: () => void }) {
  const copy = useCopy(text);
  const words = useCopy(dutyWords);
  const client = useQueryClient();
  const { workspace } = useWorkspace();
  const scripts = useQuery(queries.scripts(workspace.id)).data;
  const connections = useQuery(queries.connections(workspace.id)).data;
  const [choice, setChoice] = useState<TriggerChoice>("cron");
  const [value, setValue] = useState("{}");
  const input = parseJsonObject(value);
  const canPoll =
    !!scripts?.length && workingConnections(connections ?? []).length > 0;
  const create = useMutation({
    mutationFn: (duty: DutyDefinition) => api.duties.create(workspace.id, duty),
    onSuccess: async () => {
      close();
      await client.invalidateQueries(queries.duties(workspace.id));
    },
  });
  return (
    <Modal title={copy.title} close={close} wide>
      <form
        className={formClass}
        onSubmit={onSubmit(
          (form) => input && create.mutate(newDuty(form, input)),
        )}
      >
        <Hint>{copy.help}</Hint>
        <Field label={copy.name}>
          <Input
            name="title"
            required
            maxLength={TITLE_MAX}
            autoComplete="off"
          />
        </Field>
        <Field label={words.goal} hint={copy.goalHint}>
          <Textarea name="goal" required rows={5} maxLength={GOAL_MAX} />
        </Field>
        <JsonField
          object
          label={copy.input}
          hint={copy.inputHint}
          rows={3}
          value={value}
          onChange={setValue}
        />
        <Group legend={copy.trigger}>
          <NativeSelect
            name="trigger"
            aria-label={copy.trigger}
            value={choice}
            onChange={(event) => setChoice(event.target.value as TriggerChoice)}
          >
            {Object.entries(words.trigger).map(([value, label]) => (
              <option key={value} value={value}>
                {label}
              </option>
            ))}
          </NativeSelect>
          <TriggerFields key={choice} choice={choice} />
        </Group>
        {bringsEvents(choice) && (
          <Group legend={copy.events}>
            <ScriptField
              name="filter_script"
              label={words.filter}
              hint={copy.filterHint}
              none={copy.noFilter}
            />
            <div className="grid gap-1">
              <Check name="coalesce_by_key">{words.latestPerKey}</Check>
              <Hint className="pl-[22px]">{copy.coalesceHint}</Hint>
            </div>
          </Group>
        )}
        <div className={pairClass}>
          <Field label={words.participants}>
            <Input
              name="participants"
              type="number"
              required
              min={1}
              max={MAX_PARTICIPANTS}
              defaultValue={DEFAULT_PARTICIPANTS}
            />
          </Field>
          <CreditsField
            name="limit"
            label={words.limit}
            hint={copy.limitHint}
          />
        </div>
        <FormFooter
          label={copy.save}
          pending={create.isPending}
          disabled={!input || (choice === "poll" && !canPoll)}
          error={create.error}
          cancel={close}
        />
      </form>
    </Modal>
  );
}

function TriggerFields({ choice }: { choice: TriggerChoice }) {
  const copy = useCopy(text);
  switch (choice) {
    case "cron":
      return (
        <div className={pairClass}>
          <Field label={copy.expression} hint={copy.expressionHint}>
            <Input
              name="expression"
              required
              defaultValue="0 9 * * 1-5"
              autoComplete="off"
              spellCheck={false}
              className="font-mono"
            />
          </Field>
          <TimeZoneField />
        </div>
      );
    case "interval":
      return <GapFields />;
    case "webhook":
      return <Hint>{copy.webhook}</Hint>;
    case "workspace_event":
      return (
        <Field label={copy.topic} hint={copy.topicHint}>
          <Input
            name="topic"
            required
            maxLength={TOPIC_MAX}
            autoComplete="off"
            spellCheck={false}
            className="font-mono"
          />
        </Field>
      );
    case "poll":
      return (
        <>
          <ScriptField
            name="poll_script"
            required
            label={copy.script}
            hint={copy.scriptHint}
            none={copy.choose}
          />
          <PollConnection />
          <GapFields />
        </>
      );
  }
}

function PollConnection() {
  const copy = useCopy(text);
  const words = useCopy(dutyWords);
  const { workspace } = useWorkspace();
  const connections = useQuery(queries.connections(workspace.id));
  return (
    <Loaded query={connections}>
      {(all) => {
        const working = workingConnections(all);
        return (
          <>
            {working.length === 0 && <Notice>{copy.noConnections}</Notice>}
            <Field label={words.reads} hint={copy.readsHint}>
              <NativeSelect name="poll_connection" required defaultValue="">
                <option value="">{copy.choose}</option>
                {working.map(({ id, name }) => (
                  <option key={id} value={id}>
                    {name}
                  </option>
                ))}
              </NativeSelect>
            </Field>
          </>
        );
      }}
    </Loaded>
  );
}

function TimeZoneField() {
  const copy = useCopy(text);
  const own = Intl.DateTimeFormat().resolvedOptions().timeZone;
  return (
    <Field label={copy.zone}>
      <NativeSelect name="time_zone" defaultValue={own}>
        {!zones.includes(own) && <option value={own}>{own}</option>}
        {zones.map((zone) => (
          <option key={zone} value={zone}>
            {zone}
          </option>
        ))}
      </NativeSelect>
    </Field>
  );
}

function GapFields() {
  const copy = useCopy(text);
  const [unit, setUnit] = useState<number>(3_600);
  return (
    <div className={pairClass}>
      <Field label={copy.every}>
        <Input
          name="every"
          type="number"
          required
          min={Math.ceil(MIN_POLL_SECONDS / unit)}
          max={Math.floor(MAX_GAP_SECONDS / unit)}
          defaultValue={1}
        />
      </Field>
      <Field label={copy.unit}>
        <NativeSelect
          name="unit"
          value={unit}
          onChange={(event) => setUnit(Number(event.target.value))}
        >
          {units.map(([name, seconds]) => (
            <option key={name} value={seconds}>
              {copy[name]}
            </option>
          ))}
        </NativeSelect>
      </Field>
    </div>
  );
}

function ScriptField({
  name,
  label,
  hint,
  none,
  required = false,
}: {
  name: string;
  label: string;
  hint: string;
  /** Words for choosing no Script. */
  none: string;
  required?: boolean;
}) {
  const copy = useCopy(text);
  const { workspace } = useWorkspace();
  const scripts = useQuery(queries.scripts(workspace.id));
  return (
    <Loaded query={scripts}>
      {(all) => (
        <>
          {required && all.length === 0 && <Notice>{copy.noScripts}</Notice>}
          <Field label={label} hint={hint}>
            <NativeSelect name={name} required={required} defaultValue="">
              <option value="">{none}</option>
              {all.map((script) => (
                <option key={script.id} value={script.id}>
                  {scriptLabel(script)}
                </option>
              ))}
            </NativeSelect>
          </Field>
        </>
      )}
    </Loaded>
  );
}
