import { useQuery } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { useState } from "react";
import { queries } from "../api/queries";
import type { TaskUsage, Usage, UsageAttempt } from "../api/types";
import { Loaded } from "../components/form";
import {
  Disclosure,
  Hint,
  RowList,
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
import { formatCredits, formatDateTime, shortId } from "../format";
import { useTenant } from "../tenants/context";
import { isOnePlace } from "../tenants/model";
import { localized, useCopy, useI18n } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { AllowanceView } from "./allowance";
import { attemptTone, orderAttempts, shareOf } from "./model";

const text = localized<{
  month: (workspace: string) => string;
  monthHelp: string;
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
    month: (workspace) => `This month in ${workspace}`,
    monthHelp:
      "Every model call here counts, whoever asked for it. The Tenant Budget limits all Workspaces together and applies in any case.",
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
    attemptsHelp:
      "Before a call leaves, the most it can cost is reserved; its receipt settles the real cost. Calls that are not settled yet come first.",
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
    month: (workspace) => `今月の ${workspace}`,
    monthHelp:
      "誰の依頼でも、ここでのモデル呼び出しはすべて数えます。これとは別に、全ワークスペースの合計に対するテナントの予算が必ず適用されます。",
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
    attemptsHelp:
      "送信前に最大費用を予約し、受領記録が届いた時点で実際の費用を確定します。まだ確定していない呼び出しを先に表示します。",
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

/** What one Workspace spent this month: by Task, then call by call. */
export function WorkspaceUsage() {
  const copy = useCopy(text);
  const { tenant, workspaces } = useTenant();
  const { workspace } = useWorkspace();
  const usage = useQuery(queries.usage(workspace.id));
  // The only Workspace of a person spends what the Tenant does.
  const repeats =
    isOnePlace(tenant.kind, workspaces) &&
    workspace.monthly_budget_nanocredits === null;
  return (
    <Loaded query={usage}>
      {(month) => (
        <>
          {!repeats && (
            <Section
              title={copy.month(workspace.label)}
              description={copy.monthHelp}
            >
              <AllowanceView allowance={month.workspace} />
            </Section>
          )}
          <TaskSection tasks={month.tasks} />
          <AttemptLedger usage={month} />
        </>
      )}
    </Loaded>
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

/** Closed at first: few people check single calls. */
function AttemptLedger({ usage }: { usage: Usage }) {
  const copy = useCopy(text);
  const { locale } = useI18n();
  const { workspace } = useWorkspace();
  const [shown, setShown] = useState(PAGE);
  const attempts = orderAttempts(usage.attempts);
  const titles = new Map(usage.tasks.map((task) => [task.task_id, task.title]));
  return (
    <Disclosure
      summary={`${copy.attempts} (${attempts.length})`}
      className="border-t border-border pt-4"
    >
      <Hint>{copy.attemptsHelp}</Hint>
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
    </Disclosure>
  );
}
