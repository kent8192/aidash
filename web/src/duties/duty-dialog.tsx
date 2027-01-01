import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { api } from "../api/client";
import { queries } from "../api/queries";
import type { DutyDefinition } from "../api/types";
import timeZoneList from "./setting-time-zones.txt?raw";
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
import { useWorkforce } from "../tasks/use-workforce";
import {
  DEFAULT_CONCURRENCY,
  DEFAULT_PARTICIPANTS,
  MAX_PARTICIPANTS,
} from "../tasks/model";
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
    title: "Create Duty",
    help: "Saved initially as a draft. Review and enable it when ready to start automation.",
    name: "Duty title",
    goalHint:
      "Used as the immutable Goal for each triggered Task. Event payloads provide input only and cannot alter this Goal.",
    input: "Static input (JSON)",
    inputHint:
      "Optional fixed JSON parameters passed to every Task launched by this Duty.",
    trigger: "Trigger type",
    expression: "Cron expression",
    expressionHint:
      "Minute, hour, day, month, weekday (e.g. 0 9 * * 1-5 for weekdays at 09:00).",
    zone: "Time zone",
    every: "Interval",
    unit: "Unit",
    minutes: "minutes",
    hours: "hours",
    days: "days",
    topic: "Event topic",
    topicHint: "Exact Workspace event identifier to subscribe to.",
    webhook:
      "The webhook endpoint URL is generated on save; the signing secret is revealed once when you enable the Duty.",
    script: "Polling Script tool",
    scriptHint:
      "Receives the previous cursor and returns new events along with the next cursor.",
    readsHint:
      "Connection polled by the Script. Ensure the Script's permissions allow calling this Connection.",
    noConnections:
      "No active Connections are available in this Workspace to poll.",
    events: "Event processing",
    filterHint:
      "Optional Script returning true for events that should trigger a Task.",
    choose: "Select…",
    noFilter: "No filter (run all)",
    noScripts: "No Script tools are registered in the Tenant Registry yet.",
    coalesceHint:
      "Retains only the newest pending update per key while busy. Full event history is still preserved.",
    save: "Save draft",
  },
  {
    title: "定期タスクを作成",
    help: "まずは下書きとして保存されます。内容を確認して有効化するまで自動実行されません。",
    name: "タイトル",
    goalHint:
      "起動される各タスクのゴールになります。イベントデータは入力としてのみ渡され、ゴールを変更できません。",
    input: "固定入力（JSON）",
    inputHint:
      "起動するすべてのタスクへ共通で渡す設定値などを JSON で指定できます。",
    trigger: "トリガー設定",
    expression: "Cron スケジュール",
    expressionHint:
      "分・時・日・月・曜日で指定します（例: 0 9 * * 1-5 で平日 9:00）。",
    zone: "タイムゾーン",
    every: "実行間隔",
    unit: "単位",
    minutes: "分",
    hours: "時間",
    days: "日",
    topic: "イベントトピック",
    topicHint: "購読するワークスペースイベントの正確な名前を入力してください。",
    webhook:
      "Webhook URL は保存時に発行され、署名シークレットは有効化時に 1 回限り表示されます。",
    script: "監視スクリプトツール",
    scriptHint:
      "前回のカーソルを受け取り、新着イベントと次回カーソルを返すスクリプトを選びます。",
    readsHint:
      "監視対象となる接続です。スクリプト側でもこの接続の呼び出し権限が必要です。",
    noConnections: "このワークスペースにポーリング可能な接続がありません。",
    events: "イベント処理ルール",
    filterHint:
      "任意。タスクを起動すべきイベントに対して true を返すスクリプトを指定できます。",
    choose: "選択してください…",
    noFilter: "フィルタなし（全件実行）",
    noScripts: "テナントレジストリにスクリプトツールが登録されていません。",
    coalesceHint:
      "混雑時にキーごとの最新イベントのみを配信対象にします。全イベント履歴は保持されます。",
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
export const DutyDialog = ({ close }: { close: () => void }) => {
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
        <Roster />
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
};

const TriggerFields = ({ choice }: { choice: TriggerChoice }) => {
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
};

const PollConnection = () => {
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
};

const TimeZoneField = () => {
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
};

const GapFields = () => {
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
};

const ScriptField = ({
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
}) => {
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
};

const rosterText = localized(
  {
    start: "Initial Participants",
    help: "Available for help when starting count is zero",
    update: "Automatically update compatible versions",
    limit: "Max concurrent Participants",
    empty: "Add an Agent to start work.",
  },
  {
    start: "開始時の参加者数",
    help: "開始人数がゼロの場合は協力要請で参加",
    update: "権限や費用の条件が変わらない場合に自動更新",
    limit: "最大同時実行数",
    empty: "担当エージェントを追加してください。",
  },
);
const Roster = () => {
  const { agents } = useWorkforce();
  const copy = useCopy(rosterText);
  const [counts, setCounts] = useState<Record<string, number>>({});
  return (
    <Loaded query={agents}>
      {(all) => {
        const count = (id: string) =>
          counts[id] ?? (all.length === 1 ? DEFAULT_PARTICIPANTS : 0);
        const total = all.reduce((sum, { id }) => sum + count(id), 0);
        return (
          <>
            {all.map(({ name, id, version }) => (
              <Group key={id + ":" + version} legend={name + " v" + version}>
                <input type="hidden" name="agent" value={id} />
                <input type="hidden" name={"version-" + id} value={version} />
                <Field label={copy.start}>
                  <Input
                    type="number"
                    required
                    min={0}
                    max={MAX_PARTICIPANTS}
                    name={"count-" + id}
                    defaultValue={count(id)}
                    onChange={(e) =>
                      setCounts({ ...counts, [id]: Number(e.target.value) })
                    }
                  />
                </Field>
                {count(id) === 0 && (
                  <Check name={"helper-" + id}>{copy.help}</Check>
                )}
                <Check name={"update-" + id}>{copy.update}</Check>
              </Group>
            ))}
            {!total && <Notice>{copy.empty}</Notice>}
            <Field label={copy.limit}>
              <Input
                type="number"
                name="concurrency"
                required
                min={total || MAX_PARTICIPANTS + 1}
                max={MAX_PARTICIPANTS}
                defaultValue={DEFAULT_CONCURRENCY}
              />
            </Field>
          </>
        );
      }}
    </Loaded>
  );
};
