import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useNavigate } from "@tanstack/react-router";
import { useEffect, useId, useRef, useState, type ReactNode } from "react";
import { harnessNames, type EngineSupply } from "../agents/engine";
import { api } from "../api/client";
import { queries, refreshRegistry } from "../api/queries";
import type { Agent, AgentEngine, Task } from "../api/types";
import { CreditsField } from "../components/credits-field";
import { FormFooter, onSubmit } from "../components/form";
import { Disclosure, formClass, Hint, pairClass } from "../components/patterns";
import { Button } from "../components/ui/button";
import { Input } from "../components/ui/input";
import { Textarea } from "../components/ui/textarea";
import { FilePicker } from "../files/file-picker";
import { formatNames } from "../format";
import { AskAdministrator } from "../setup/ask-administrator";
import { EngineSetup } from "../setup/engine-setup";
import { freeName, type Repair } from "../setup/model";
import { useTenant } from "../tenants/context";
import { Field, localized, Modal, useCopy, useI18n } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { AgentPicker } from "./agent-picker";
import {
  DEFAULT_CONCURRENCY,
  DEFAULT_JUDGMENT_ATTEMPTS,
  DEFAULT_PARTICIPANTS,
  MAX_JUDGMENT_ATTEMPTS,
  newTask,
  TITLE_MAX,
} from "./model";
import { ScaleFields } from "./scale-fields";
import { startOf } from "./start-model";
import { useTaskDraft } from "./use-draft";
import { useWorkforce } from "./use-workforce";

const text = localized(
  {
    title: "New Task",
    request: "Describe your Goal",
    requestHint:
      "Becomes Goal rev 1 and starts immediately. Include clear acceptance criteria so the Goal Judge can verify completion.",
    files: "Attach files",
    chosenFiles: (count: number) => `Input files (${count} selected)`,
    limit: "Task budget cap (credits)",
    limitHint:
      "Optional. Monthly Workspace and Tenant Budgets still apply. A portion is reserved for Goal judgment.",
    more: "Title & judgment cap",
    name: "Task title",
    nameHint:
      "Optional — generated automatically from your request if left blank.",
    attempts: "Max judgment attempts",
    attemptsHint: "Task pauses for your input once this limit is reached.",
    start: "Launch Task",
    summary: "Execution settings",
    moreAgents: (count: number) => `+${count} more`,
    scale: (start: number, most: number) =>
      `${start} initial, up to ${most} concurrent`,
    noLimit: "No Task cap",
    change: "Customize",
    setUp: "Configure an Agent engine",
    setUpBody: (agents: boolean): string =>
      agents
        ? "No configured Agents are currently runnable. Your request is preserved and will launch once an engine is ready."
        : "No Agents are configured yet. Set up an engine below and Aidash will create a general-purpose Agent and start your Task immediately.",
    memberBody: "No runnable Agents are configured in this Tenant yet.",
    notNow: "Cancel",
    starterDescription: "General-purpose peer Agent.",
    starterInstructions:
      "Review the Goal, choose high-impact work, coordinate with peers, and deliver verified results.",
  },
  {
    title: "新規タスク",
    request: "達成したいゴールを入力",
    requestHint:
      "この内容がゴール v1 として登録され、直ちに作業が始まります。完了条件を明記するとゴール判定が正確になります。",
    files: "入力ファイルを添付",
    chosenFiles: (count) => `入力ファイル（${count} 件選択中）`,
    limit: "タスク予算上限（クレジット）",
    limitHint:
      "任意。月間のワークスペース・テナント予算は常に適用されます。一部はゴール判定用に確保されます。",
    more: "タイトルと判定回数",
    name: "タスクタイトル",
    nameHint: "任意。空欄の場合はゴール本文から自動生成されます。",
    attempts: "ゴール判定の最大試行回数",
    attemptsHint: "上限に達すると依頼者の判断待ちになります。",
    start: "タスクを開始",
    summary: "実行設定の概要",
    moreAgents: (count) => `ほか ${count} 体`,
    scale: (start, most) => `開始 ${start} 体・最大同時 ${most} 体`,
    noLimit: "個別上限なし",
    change: "設定を変更",
    setUp: "エージェントの実行基盤を設定",
    setUpBody: (agents) =>
      agents
        ? "現在実行可能なエージェントがありません。入力した依頼内容は保持され、エンジンが整い次第タスクを開始します。"
        : "まだエージェントが設定されていません。実行基盤を登録すると汎用エージェントが自動作成され、そのままタスクを開始できます。",
    memberBody: "このテナントにはまだ実行可能なエージェントがありません。",
    notNow: "あとで設定",
    starterDescription: "幅広いタスクに対応する汎用エージェント",
    starterInstructions:
      "ゴールを確認し、必要な作業を自ら選択して進めてください。",
  },
);

type Workforce = { agents: Agent[]; supply: EngineSupply };
type Started =
  | { kind: "started"; task: Task }
  | { kind: "set_up"; repair: Repair | null };

/**
 * The request that becomes the Goal. Everything else has a default, and what
 * is missing to start at all is set up right here.
 */
export function NewTaskForm({ cancel }: { cancel?: () => void }) {
  const copy = useCopy(text);
  const client = useQueryClient();
  const navigate = useNavigate();
  const { tenant, administers } = useTenant();
  const { workspace } = useWorkspace();
  const { draft, setDraft, clear } = useTaskDraft();
  const { agents, newest, supply, read } = useWorkforce();
  const form = useRef<HTMLFormElement>(null);
  const [detailed, setDetailed] = useState(false);
  const [missing, setMissing] = useState<{ repair: Repair | null }>();
  const known = agents.data && supply && { agents: agents.data, supply };

  /** The first Agent of a Tenant, which nobody should have to describe. */
  const makeAgent = async (
    engine: AgentEngine,
    { agents, supply }: Workforce,
  ) => {
    const name =
      engine.kind === "external_acp"
        ? harnessNames[engine.harness]
        : (supply.models.find(({ id }) => id === engine.model_id)?.label ??
          "Agent");
    const agent = await api.agents.create(tenant.id, {
      name: freeName(name, agents, " "),
      description: copy.starterDescription,
      instructions: copy.starterInstructions,
      engine,
      skill_ids: [],
      plugin_ids: [],
      removed_default_tools: [],
    });
    void refreshRegistry(client, tenant.id, "agents");
    return agent;
  };
  const start = useMutation({
    mutationFn: async (values: FormData): Promise<Started> => {
      const plan = (workforce: Workforce) =>
        startOf({ ...workforce, picked: draft.agents, newest });
      let workforce = known;
      let next = workforce && plan(workforce);
      if (!workforce || next?.kind !== "start") {
        workforce = await read();
        next = plan(workforce);
      }
      if (next.kind === "set_up") return next;
      if (next.kind === "make_agent" && !administers)
        return { kind: "set_up", repair: null };
      const named =
        next.kind === "make_agent"
          ? [await makeAgent(next.engine, workforce)]
          : next.named
            ? next.agents
            : [];
      const task = await api.tasks.create(
        workspace.id,
        newTask(values, { input_file_ids: draft.files, agents: named }),
      );
      return { kind: "started", task };
    },
    onSuccess: async (result) => {
      if (result.kind === "set_up") {
        setMissing({ repair: result.repair });
        return;
      }
      clear();
      void client.invalidateQueries(queries.tasks(workspace.id));
      await navigate({
        to: "/w/$ws/tasks/$task",
        params: { ws: workspace.id, task: result.task.id },
      });
    },
  });
  const goOn = () => {
    setMissing(undefined);
    if (form.current) start.mutate(new FormData(form.current));
  };
  const usual = known && startOf({ ...known, picked: draft.agents, newest });
  return (
    <div className={formClass}>
      <form
        ref={form}
        aria-label={copy.title}
        className={formClass}
        onSubmit={onSubmit((values) => {
          setMissing(undefined);
          start.mutate(values);
        })}
      >
        <Field label={copy.request} hint={copy.requestHint}>
          <Textarea
            name="request"
            required
            rows={6}
            value={draft.request}
            onChange={(event) =>
              setDraft((written) => ({
                ...written,
                request: event.target.value,
              }))
            }
          />
        </Field>
        <Disclosure
          summary={
            draft.files.length > 0
              ? copy.chosenFiles(draft.files.length)
              : copy.files
          }
        >
          <FilePicker
            chosen={draft.files}
            choose={(change) =>
              setDraft((written) => ({
                ...written,
                files: change(written.files),
              }))
            }
          />
        </Disclosure>
        {detailed ? (
          <>
            <AgentPicker
              chosen={draft.agents}
              choose={(change) =>
                setDraft((written) => ({
                  ...written,
                  agents: change(written.agents),
                }))
              }
            />
            <ScaleFields />
            <CreditsField
              name="limit"
              label={copy.limit}
              hint={copy.limitHint}
            />
            <Disclosure summary={copy.more}>
              <div className={pairClass}>
                <Field label={copy.name} hint={copy.nameHint}>
                  <Input
                    name="title"
                    maxLength={TITLE_MAX}
                    autoComplete="off"
                  />
                </Field>
                <Field label={copy.attempts} hint={copy.attemptsHint}>
                  <Input
                    name="judgment_attempts"
                    type="number"
                    required
                    min={1}
                    max={MAX_JUDGMENT_ATTEMPTS}
                    defaultValue={DEFAULT_JUDGMENT_ATTEMPTS}
                  />
                </Field>
              </div>
            </Disclosure>
          </>
        ) : (
          <Summary
            agents={usual?.kind === "start" ? usual.agents : []}
            change={() => setDetailed(true)}
          />
        )}
        {!(missing && administers) && (
          <FormFooter
            label={copy.start}
            pending={start.isPending}
            disabled={!draft.request.trim()}
            error={start.error}
            cancel={cancel}
          />
        )}
      </form>
      {missing && (
        <SetupCard
          title={copy.setUp}
          body={
            administers
              ? copy.setUpBody((agents.data ?? []).length > 0)
              : copy.memberBody
          }
        >
          {administers ? (
            <>
              <EngineSetup repair={missing.repair} ready={goOn} />
              <Button
                type="button"
                variant="ghost"
                size="sm"
                className="justify-self-start"
                onClick={() => setMissing(undefined)}
              >
                {copy.notNow}
              </Button>
            </>
          ) : (
            <AskAdministrator />
          )}
        </SetupCard>
      )}
    </div>
  );
}

/** Everything that has a default, in one line. */
function Summary({ agents, change }: { agents: Agent[]; change: () => void }) {
  const copy = useCopy(text);
  const { locale } = useI18n();
  return (
    <div
      role="group"
      aria-label={copy.summary}
      className="flex min-w-0 flex-wrap items-center gap-x-3 gap-y-1 text-xs text-muted-foreground"
    >
      {agents.length > 0 && (
        <span className="min-w-0 text-foreground [overflow-wrap:anywhere]">
          {formatNames(
            agents.map(({ name }) => name),
            locale,
            copy.moreAgents,
          )}
        </span>
      )}
      <span className="tabular">
        {copy.scale(DEFAULT_PARTICIPANTS, DEFAULT_CONCURRENCY)}
      </span>
      <span>{copy.noLimit}</span>
      <Button type="button" variant="outline" size="sm" onClick={change}>
        {copy.change}
      </Button>
    </div>
  );
}

/** What stands between the request and its start. */
function SetupCard({
  title,
  body,
  children,
}: {
  title: string;
  body: string;
  children: ReactNode;
}) {
  const id = useId();
  const heading = useRef<HTMLHeadingElement>(null);
  // It takes the place of the button that was just pressed.
  useEffect(() => heading.current?.focus(), []);
  return (
    <section
      aria-labelledby={id}
      className="grid min-w-0 gap-4 rounded-md border border-brand-line bg-surface p-3.5"
    >
      <header className="grid gap-1">
        <h3
          id={id}
          ref={heading}
          tabIndex={-1}
          className="text-[13px] font-semibold outline-none"
        >
          {title}
        </h3>
        <Hint>{body}</Hint>
      </header>
      {children}
    </section>
  );
}

export function NewTaskDialog({ close }: { close: () => void }) {
  const copy = useCopy(text);
  return (
    <Modal title={copy.title} close={close} wide>
      <NewTaskForm cancel={close} />
    </Modal>
  );
}
