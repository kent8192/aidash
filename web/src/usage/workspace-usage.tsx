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
import { Button } from "../components/ui/button";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "../components/ui/table";
import { formatCount, formatDateTime, shortId } from "../format";
import { useTenant } from "../tenants/context";
import { isOnePlace } from "../tenants/model";
import { localized, useCopy, useI18n } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { attemptCost, attemptTone, orderAttempts, spendingLine } from "./model";
import { SpendingFacts } from "./spending-facts";

const text = localized<{
  month: (workspace: string) => string;
  monthHelp: string;
  tasks: string;
  tasksHelp: string;
  noTasks: string;
  taskTokens: (input: string, output: string) => string;
  attempts: string;
  attemptsHelp: string;
  noAttempts: string;
  when: string;
  task: string;
  purpose: string;
  purposes: Record<UsageAttempt["purpose"], string>;
  tokens: string;
  cost: string;
  state: string;
  states: Record<UsageAttempt["state"], string>;
  more: string;
}>(
  {
    month: (workspace) => `Monthly spend: ${workspace}`,
    monthHelp:
      "Includes all model calls in this Workspace regardless of requester.",
    tasks: "Spend by Task",
    tasksHelp:
      "What each Task has used since it started. Dreaming counts only toward the Workspace.",
    noTasks: "No Task usage recorded yet.",
    taskTokens: (input, output) => `Tokens: ${input} in / ${output} out`,
    attempts: "Model dispatch log",
    attemptsHelp:
      "Every call is logged before dispatch and settled when actual usage arrives. Unsettled dispatches appear first. An External Agent's turn shows no cost of its own because each of its requests is logged separately.",
    noAttempts: "No model dispatches recorded this month.",
    when: "Timestamp",
    task: "Task",
    purpose: "Category",
    purposes: {
      work: "Execution",
      judgment: "Goal Judge",
      dreaming: "Dreaming",
    },
    tokens: "Tokens (in / out)",
    cost: "Cost",
    state: "Status",
    states: {
      dispatched: "In flight",
      unknown: "Outcome unconfirmed",
      completed: "Settled",
      rejected: "Not dispatched",
    },
    more: "Load more",
  },
  {
    month: (workspace) => `今月の利用状況: ${workspace}`,
    monthHelp:
      "依頼者にかかわらず、このワークスペース内の全モデル呼び出しが集計されます。",
    tasks: "タスク別内訳",
    tasksHelp:
      "各タスクの開始からの累計です。Dreaming の利用はワークスペースにのみ集計されます。",
    noTasks: "利用が発生したタスクはまだありません。",
    taskTokens: (input, output) => `トークン: 入力 ${input} / 出力 ${output}`,
    attempts: "モデル呼び出し履歴",
    attemptsHelp:
      "呼び出しは送信前に記録され、実際の利用量が届くと精算されます。未精算の呼び出しが先頭に表示されます。外部エージェントのターンは、個々のリクエストが別に記録されるため費用を表示しません。",
    noAttempts: "今月のモデル呼び出しはまだありません。",
    when: "日時",
    task: "タスク",
    purpose: "用途",
    purposes: {
      work: "タスク実行",
      judgment: "ゴール判定",
      dreaming: "Dreaming",
    },
    tokens: "トークン（入力 / 出力）",
    cost: "費用",
    state: "ステータス",
    states: {
      dispatched: "実行中",
      unknown: "結果未確認",
      completed: "精算済み",
      rejected: "未送信",
    },
    more: "さらに読み込む",
  },
);

/** What one Workspace spent this month: by Task, then call by call. */
export const WorkspaceUsage = () => {
  const copy = useCopy(text);
  const { tenant, workspaces } = useTenant();
  const { workspace } = useWorkspace();
  const usage = useQuery(queries.usage(workspace.id));
  // The only Workspace of a person spends what the Tenant does.
  const repeats = isOnePlace(tenant.kind, workspaces);
  return (
    <Loaded query={usage}>
      {(month) => (
        <>
          {!repeats && (
            <Section
              title={copy.month(workspace.label)}
              description={copy.monthHelp}
            >
              <SpendingFacts spending={month.workspace} />
            </Section>
          )}
          <TaskSection tasks={month.tasks} />
          <AttemptLedger usage={month} />
        </>
      )}
    </Loaded>
  );
};

const TaskSection = ({ tasks }: { tasks: TaskUsage[] }) => {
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
};

const TaskRow = ({ task }: { task: TaskUsage }) => {
  const copy = useCopy(text);
  const { locale } = useI18n();
  const { workspace } = useWorkspace();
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
          {spendingLine(task, locale)}
        </span>
      </p>
      <p className="text-[11px] text-faint tabular">
        {copy.taskTokens(
          formatCount(task.input_tokens, locale),
          formatCount(task.output_tokens, locale),
        )}
      </p>
    </div>
  );
};

const PAGE = 50;

/** Closed at first: few people check single calls. */
const AttemptLedger = ({ usage }: { usage: Usage }) => {
  const copy = useCopy(text);
  const { locale } = useI18n();
  const { workspace } = useWorkspace();
  const [shown, setShown] = useState(PAGE);
  const attempts = orderAttempts(usage.attempts);
  const tokens = (count: number | null) =>
    count === null ? "—" : formatCount(count, locale);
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
              <TableHead className="text-right">{copy.tokens}</TableHead>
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
                <TableCell className="whitespace-nowrap text-right text-xs tabular">
                  {tokens(attempt.input_tokens)} /{" "}
                  {tokens(attempt.output_tokens)}
                </TableCell>
                <TableCell className="whitespace-nowrap text-right text-xs tabular">
                  {attemptCost(attempt, locale)}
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
};
