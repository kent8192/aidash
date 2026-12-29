import { useQuery } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { UsagePanel } from "@slots/usage";
import { useState } from "react";
import { queries } from "../api/queries";
import type { TaskUsage, Usage, UsageAttempt } from "../api/types";
import { CreditsField } from "../components/credits-field";
import { FormFooter, Loaded, onSubmit } from "../components/form";
import {
  Disclosure,
  Hint,
  MainColumn,
  RowList,
  ScreenHeader,
  Section,
  StateBadge,
} from "../components/patterns";
import { ShareBar } from "../components/share-bar";
import { Button } from "../components/ui/button";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "../components/ui/table";
import {
  formatCredits,
  formatDateTime,
  formatMonth,
  parseCredits,
  shortId,
} from "../format";
import { localized, useCopy, useI18n } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { useWorkspaceUpdate } from "../workspaces/use-update";
import { AllowanceView } from "./allowance";
import { attemptTone, orderAttempts, shareOf } from "./model";

const text = localized<{
  title: string;
  month: string;
  monthHelp: string;
  budget: string;
  budgetHelp: string;
  budgetLabel: string;
  budgetHint: string;
  ownerOnly: string;
  save: string;
  tasks: string;
  tasksHelp: string;
  noTasks: string;
  taskSummary: (spent: string, limit: string | null) => string;
  details: string;
  attempts: string;
  attemptsHelp: string;
  noAttempts: string;
  when: string;
  task: string;
  purpose: string;
  purposes: Record<UsageAttempt["purpose"], string>;
  most: string;
  cost: string;
  state: string;
  states: Record<UsageAttempt["state"], string>;
  more: string;
}>(
  {
    title: "Budget and usage",
    month: "This month",
    monthHelp:
      "Every model call here counts, whoever asked for it. Before a call leaves, the most it can cost is reserved; its receipt settles the real cost.",
    budget: "Monthly Budget",
    budgetHelp:
      "When it runs out, no further call leaves until the next month or until you raise it.",
    budgetLabel: "Credits each month",
    budgetHint: "Leave it empty for no limit.",
    ownerOnly: "Only the Owner can change the Budget.",
    save: "Save Budget",
    tasks: "By Task",
    tasksHelp:
      "Part of each limit is kept back for the Goal judge, so that finished work can still be judged.",
    noTasks: "No Task has spent anything this month.",
    taskSummary: (spent, limit) =>
      limit === null
        ? `${spent} credits, no limit`
        : `${spent} of ${limit} credits`,
    details: "Reservations and headroom",
    attempts: "Model calls",
    attemptsHelp: "Calls whose cost is not settled yet come first.",
    noAttempts: "No model call yet this month.",
    when: "Time",
    task: "Task",
    purpose: "For",
    purposes: {
      work: "Work",
      judgment: "Goal judgment",
      dreaming: "Dreaming",
    },
    most: "Reserved",
    cost: "Cost",
    state: "State",
    states: {
      dispatched: "Reserved",
      unknown: "Outcome unknown",
      completed: "Settled",
      rejected: "Not sent",
    },
    more: "Show more",
  },
  {
    title: "予算と使用量",
    month: "今月",
    monthHelp:
      "誰の依頼でも、ここでのモデル呼び出しはすべて数えます。送信前に最大費用を予約し、受領記録が届いた時点で実際の費用を確定します。",
    budget: "月間予算",
    budgetHelp:
      "使い切ると、翌月になるか予算を増やすまで、新しい呼び出しは行われません。",
    budgetLabel: "1 か月のクレジット",
    budgetHint: "空のままにすると、上限なしになります。",
    ownerOnly: "予算を変更できるのはオーナーだけです。",
    save: "予算を保存",
    tasks: "タスク別",
    tasksHelp:
      "終わった作業を判定できるように、各上限の一部をゴール判定用に確保しています。",
    noTasks: "今月はまだ、どのタスクも費用を使っていません。",
    taskSummary: (spent, limit) =>
      limit === null
        ? `${spent} クレジット（上限なし）`
        : `${spent} / ${limit} クレジット`,
    details: "予約と確保分",
    attempts: "モデル呼び出し",
    attemptsHelp: "費用がまだ確定していない呼び出しを先に表示します。",
    noAttempts: "今月のモデル呼び出しはまだありません。",
    when: "日時",
    task: "タスク",
    purpose: "目的",
    purposes: {
      work: "作業",
      judgment: "ゴール判定",
      dreaming: "Dreaming",
    },
    most: "予約額",
    cost: "確定額",
    state: "状態",
    states: {
      dispatched: "予約中",
      unknown: "結果が不明",
      completed: "確定",
      rejected: "未送信",
    },
    more: "さらに表示",
  },
);

export function UsagePage() {
  const copy = useCopy(text);
  const { locale } = useI18n();
  const { workspace } = useWorkspace();
  const usage = useQuery(queries.usage(workspace.id));
  return (
    <>
      <ScreenHeader
        title={copy.title}
        meta={usage.data && formatMonth(usage.data.month, locale)}
      />
      <MainColumn>
        <Loaded query={usage}>
          {(month) => (
            <Section title={copy.month} description={copy.monthHelp}>
              <AllowanceView allowance={month.workspace} />
            </Section>
          )}
        </Loaded>
        <BudgetSection key={workspace.monthly_budget_nanocredits} />
        {usage.data && <TaskSection tasks={usage.data.tasks} />}
        {usage.data && <AttemptSection usage={usage.data} />}
        <UsagePanel />
      </MainColumn>
    </>
  );
}

function BudgetSection() {
  const copy = useCopy(text);
  const { workspace, owner } = useWorkspace();
  const update = useWorkspaceUpdate(workspace);
  return (
    <Section title={copy.budget} description={copy.budgetHelp}>
      {owner ? (
        <form
          className="grid gap-3"
          onSubmit={onSubmit((form) =>
            update.mutate({
              monthly_budget_nanocredits: parseCredits(
                String(form.get("budget")),
              ),
            }),
          )}
        >
          <CreditsField
            name="budget"
            label={copy.budgetLabel}
            hint={copy.budgetHint}
            initial={workspace.monthly_budget_nanocredits}
          />
          <FormFooter
            label={copy.save}
            pending={update.isPending}
            error={update.error}
          />
        </form>
      ) : (
        <Hint>{copy.ownerOnly}</Hint>
      )}
    </Section>
  );
}

function TaskSection({ tasks }: { tasks: TaskUsage[] }) {
  const copy = useCopy(text);
  return (
    <Section title={copy.tasks} description={copy.tasksHelp}>
      {tasks.length === 0 ? (
        <Hint>{copy.noTasks}</Hint>
      ) : (
        <RowList>
          {tasks.map((task) => (
            <TaskRow key={task.task_id} task={task} />
          ))}
        </RowList>
      )}
    </Section>
  );
}

function TaskRow({ task }: { task: TaskUsage }) {
  const copy = useCopy(text);
  const { locale } = useI18n();
  const { workspace } = useWorkspace();
  const limit = task.limit_nanocredits;
  return (
    <div className="grid gap-1.5 py-2.5">
      <p className="flex flex-wrap items-baseline justify-between gap-x-3 gap-y-0.5">
        <Link
          to="/w/$ws/tasks/$task"
          params={{ ws: workspace.id, task: task.task_id }}
          className="min-w-0 text-[13px] font-medium underline-offset-2 [overflow-wrap:anywhere] hover:underline"
        >
          {task.title}
        </Link>
        <span className="font-mono text-xs text-muted-foreground tabular">
          {copy.taskSummary(
            formatCredits(task.spent_nanocredits, locale),
            limit === null ? null : formatCredits(limit, locale),
          )}
        </span>
      </p>
      {limit !== null && (
        <ShareBar
          parts={[
            { share: shareOf(task.spent_nanocredits, limit), tone: "brand" },
            {
              share: shareOf(task.reserved_nanocredits, limit),
              tone: "warning",
            },
          ]}
        />
      )}
      <Disclosure summary={copy.details}>
        <AllowanceView allowance={task} />
      </Disclosure>
    </div>
  );
}

const PAGE = 50;

function AttemptSection({ usage }: { usage: Usage }) {
  const copy = useCopy(text);
  const { locale } = useI18n();
  const { workspace } = useWorkspace();
  const [shown, setShown] = useState(PAGE);
  const attempts = orderAttempts(usage.attempts);
  const titles = new Map(usage.tasks.map((task) => [task.task_id, task.title]));
  return (
    <Section title={copy.attempts} description={copy.attemptsHelp}>
      {attempts.length === 0 ? (
        <Hint>{copy.noAttempts}</Hint>
      ) : (
        <Table aria-label={copy.attempts}>
          <TableHeader>
            <TableRow>
              <TableHead>{copy.when}</TableHead>
              <TableHead>{copy.task}</TableHead>
              <TableHead>{copy.purpose}</TableHead>
              <TableHead className="text-right">{copy.most}</TableHead>
              <TableHead className="text-right">{copy.cost}</TableHead>
              <TableHead>{copy.state}</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {attempts.slice(0, shown).map((attempt) => (
              <TableRow key={attempt.attempt_id}>
                <TableCell className="whitespace-nowrap text-xs text-muted-foreground">
                  <time dateTime={attempt.created_at}>
                    {formatDateTime(attempt.created_at, locale)}
                  </time>
                </TableCell>
                <TableCell className="max-w-56 truncate">
                  <Link
                    to="/w/$ws/tasks/$task"
                    params={{ ws: workspace.id, task: attempt.task_id }}
                    className="underline-offset-2 hover:underline"
                  >
                    {titles.get(attempt.task_id) ?? shortId(attempt.task_id)}
                  </Link>
                </TableCell>
                <TableCell className="whitespace-nowrap">
                  {copy.purposes[attempt.purpose]}
                </TableCell>
                <TableCell className="text-right font-mono text-xs">
                  {formatCredits(attempt.reserved_nanocredits, locale)}
                </TableCell>
                <TableCell className="text-right font-mono text-xs">
                  {attempt.actual_nanocredits === null
                    ? "—"
                    : formatCredits(attempt.actual_nanocredits, locale)}
                </TableCell>
                <TableCell>
                  <StateBadge tone={attemptTone[attempt.state]}>
                    {copy.states[attempt.state]}
                  </StateBadge>
                </TableCell>
              </TableRow>
            ))}
          </TableBody>
        </Table>
      )}
      {attempts.length > shown && (
        <Button
          type="button"
          variant="outline"
          size="sm"
          className="justify-self-start"
          onClick={() => setShown(shown + PAGE)}
        >
          {copy.more}
        </Button>
      )}
    </Section>
  );
}
