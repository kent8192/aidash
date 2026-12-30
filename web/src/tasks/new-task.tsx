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
    request: "What should be done?",
    requestHint:
      "This text becomes revision 1 of the Goal, and work starts at once. Say how you will know that it is done.",
    files: "Input files",
    chosenFiles: (count: number) => `Input files, ${count} chosen`,
    limit: "Spending limit in credits",
    limitHint:
      "Optional. The monthly Budgets apply in any case. Part of it is kept back for judging the Goal.",
    more: "Title and judgments",
    name: "Title",
    nameHint: "Optional. Left empty, it comes from your request.",
    attempts: "Goal judgments at most",
    attemptsHint: "After that many the Task waits for a person.",
    start: "Start Task",
    summary: "How the Task runs",
    moreAgents: (count: number) => `${count} more`,
    scale: (start: number, most: number) =>
      `Agents ${start}, up to ${most} at once`,
    noLimit: "No limit of its own",
    change: "Change",
    setUp: "What pays for the Agents?",
    setUpBody: (agents: boolean): string =>
      agents
        ? "None of the saved Agents can work right now. Your request stays as it is, and the Task starts as soon as one of them can."
        : "No Agent can work here yet. Choose once, and an Agent for requests of any kind is made for you. Your request stays as it is, and the Task starts at once.",
    memberBody: "No Agent can work here yet.",
    notNow: "Not now",
    starterDescription: "Takes requests of any kind.",
    starterInstructions:
      "Read the Goal, decide what work it needs, and carry it out.",
  },
  {
    title: "新しいタスク",
    request: "何をしてほしいですか？",
    requestHint:
      "この文章がゴールの第 1 版になり、すぐに作業が始まります。何をもって完了とするかも書いてください。",
    files: "入力ファイル",
    chosenFiles: (count) => `入力ファイル（${count} 件を選択中）`,
    limit: "費用の上限（クレジット）",
    limitHint:
      "省略できます。月間予算はいつも適用されます。一部はゴール判定用に確保されます。",
    more: "タイトルと判定",
    name: "タイトル",
    nameHint: "省略すると、依頼内容から付けます。",
    attempts: "ゴール判定の最大回数",
    attemptsHint: "この回数に達すると、人の判断を待ちます。",
    start: "タスクを開始",
    summary: "タスクの進め方",
    moreAgents: (count) => `ほか ${count}`,
    scale: (start, most) => `エージェント ${start}、同時 ${most} まで`,
    noLimit: "上限なし",
    change: "変更",
    setUp: "エージェントの費用は何で支払いますか？",
    setUpBody: (agents) =>
      agents
        ? "登録済みのエージェントは、いまどれも動けません。書いた内容はそのまま残り、どれかが動けるようになるとタスクが始まります。"
        : "まだここで動けるエージェントがありません。一度選ぶと、依頼全般を担当するエージェントを 1 つ作ります。書いた内容はそのまま残り、すぐにタスクが始まります。",
    memberBody: "まだここで動けるエージェントがありません。",
    notNow: "あとにする",
    starterDescription: "依頼全般を担当",
    starterInstructions: "ゴールを読み、必要な作業を自分で決めて進める。",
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
