import { useQuery } from "@tanstack/react-query";
import { Activity, ChevronRight } from "lucide-react";
import { useId, useMemo, useState } from "react";
import { EngineMark, useEngineName } from "../agents/engine-mark";
import { queries } from "../api/queries";
import type { TaskRun, WorkClaim, TaskTimeline } from "../api/types";
import { CallHistory } from "../approvals/call-history";
import {
  Disclosure,
  Facts,
  Notice,
  StateBadge,
  Dot,
  type Fact,
} from "../components/patterns";
import { Button } from "../components/ui/button";
import { formatDateTime, formatRelative } from "../format";
import { cn } from "../lib/utils";
import { LivePreviewPanel } from "../live-preview/panel";
import { localized, useCopy, useI18n, type StatusTone } from "../ui";
import { useNow } from "../use-now";
import { useWorkspace } from "../workspaces/context";
import { heldClaims } from "./claims-model";
import { useTask } from "./context";
import { addressedRuns } from "./conversation-model";
import {
  DirectedMessages,
  NoticeRows,
  PeerDependencies,
  type DirectedMessage,
} from "./coordination";
import { noticesOf, type NoticeRecord } from "./notices";
import { useRunState } from "./copy";
import { detailsCopy } from "./graph/details-copy";
import {
  isWorking,
  runBoard,
  runColumns,
  runTone,
  scratchState,
  type RunColumn,
  type ScratchState,
} from "./model";

const text = localized<{
  boardLabel: string;
  boardHelp: string;
  columns: Record<RunColumn, string>;
  emptyColumn: string;
  cardDetails: string;
  specialist: string;
  holds: (work: string) => string;
  engine: string;
  version: string;
  progress: string;
  stalled: (time: string) => string;
  stalledBadge: string;
  technical: string;
  generation: string;
  worker: string;
  noWorker: string;
  lease: string;
  scratch: string;
  scratchStates: Record<ScratchState, string>;
  gap: string;
  run: string;
  more: (count: number) => string;
}>(
  {
    boardLabel: "Run Kanban board",
    boardHelp:
      "Participants collaborate as equal peers and self-select work. Select a card to inspect its execution history on the right.",
    columns: {
      ready: "Queued",
      running: "Active",
      waiting: "Waiting",
      ended: "Finished",
    },
    emptyColumn: "No Runs",
    cardDetails: "Run details",
    specialist: "Task-local Agent",
    holds: (work) => `Holding: ${work}`,
    engine: "Execution engine",
    version: "Agent version",
    progress: "Last activity",
    stalledBadge: "Stalled",
    stalled: (time) =>
      `No recent progress (flagged ${time}). Continued inactivity will release this Worker slot.`,
    technical: "Diagnostics",
    generation: "Execution generation",
    worker: "Assigned Worker",
    noWorker: "Unassigned",
    lease: "Lease expires",
    scratch: "Scratch Space",
    scratchStates: {
      fresh: "No checkpoint yet",
      checkpointed: "Checkpointed (recoverable by next Worker)",
      gap: "Restored with checkpoint gap",
    },
    gap: "A Worker interruption occurred after the latest Scratch Space checkpoint. This Run resumed from that checkpoint and is aware that uncommitted local files were lost. All published Artifacts are intact.",
    run: "Run ID",
    more: (count) => `Load ${count} more`,
  },
  {
    boardLabel: "Run カンバンボード",
    boardHelp:
      "参加者は全員対等に自律協調して作業を進めます。カードを選択すると右ペインに実行履歴を表示します。",
    columns: {
      ready: "開始待ち",
      running: "行動中",
      waiting: "待機・確認待ち",
      ended: "完了・離脱",
    },
    emptyColumn: "該当する Run はありません",
    cardDetails: "実行詳細",
    stalledBadge: "進捗停滞",
    specialist: "タスク専用エージェント",
    holds: (work) => `ロック中: ${work}`,
    engine: "実行エンジン",
    version: "エージェントバージョン",
    progress: "最終更新",
    stalled: (time) =>
      `進捗が停滞しています（${time}に検知）。改善しない場合、Worker スロットが解放されます。`,
    technical: "実行メタデータ",
    generation: "実行世代",
    worker: "担当 Worker",
    noWorker: "未割り当て",
    lease: "リース期限",
    scratch: "作業領域（Scratch Space）",
    scratchStates: {
      fresh: "チェックポイント未作成",
      checkpointed: "保存済み（別 Worker で再開可能）",
      gap: "一部欠落ありで復元",
    },
    gap: "最終チェックポイント以降に Worker が中断されました。Run は直近のチェックポイントから再開し、未保存のローカルファイルが失われたことを認識しています。公開済みの成果物はすべて保全されています。",
    run: "Run ID",
    more: (count) => `さらに ${count} 件を表示`,
  },
);

type Threads = {
  /** Whether a thread has a place beside the board. */
  beside: boolean;
  /** The Run whose thread is shown. */
  thread: string | null;
  showThread: (run: string | null) => void;
};

/** Who works on the Task, who did, and how each of them is doing. */
export const RunsView = ({
  records,
  ...threads
}: Threads & { records?: TaskTimeline }) => {
  const copy = useCopy(text);
  const { workspace } = useWorkspace();
  const { task, open } = useTask();
  const now = useNow(30_000);
  const claims = useQuery({
    ...queries.claims(workspace.id, task.id, open),
    enabled: open,
  }).data;
  const held = useMemo(() => {
    const byRun = new Map<string, WorkClaim[]>();
    for (const claim of heldClaims(claims ?? [], now))
      byRun.set(claim.holder_run_id, [
        ...(byRun.get(claim.holder_run_id) ?? []),
        claim,
      ]);
    return byRun;
  }, [claims, now]);
  const current = records?.task ?? task;
  const board = useMemo(() => runBoard(current.runs), [current.runs]);
  const delivery = useMemo(() => {
    const byRun = new Map<
      string,
      { notices: NoticeRecord[]; messages: DirectedMessage[] }
    >();
    const forRun = (id: string) => {
      const entries = byRun.get(id) ?? { notices: [], messages: [] };
      byRun.set(id, entries);
      return entries;
    };
    const notices = noticesOf(records ?? { task, activities: [] });
    for (const notice of notices) forRun(notice.run_id).notices.push(notice);
    const written = new Map(
      records?.messages.map((message) => [message.id, message]),
    );
    for (const message of written.values()) {
      const reply = message.reply_to_id
        ? written.get(message.reply_to_id)
        : undefined;
      for (const to of addressedRuns(message, reply)) {
        const directed = { message, to };
        forRun(to).messages.push(directed);
        if (message.author_kind === "run")
          forRun(message.author_id).messages.push(directed);
      }
    }
    return byRun;
  }, [records, task]);
  return (
    <div className="grid grid-cols-[minmax(0,1fr)] gap-6">
      <section
        aria-label={copy.boardLabel}
        className="@container grid min-w-0 gap-3"
      >
        <p className="max-w-3xl text-xs text-muted-foreground">
          {copy.boardHelp}
        </p>
        {/* Measured by the room that the pane beside it leaves: the columns
            stand below each other on a phone, and scroll before they squash. */}
        <div className="overflow-x-auto p-px">
          <div className="grid grid-cols-[minmax(0,1fr)] items-start gap-3 @xl:grid-cols-[repeat(4,minmax(240px,1fr))]">
            {runColumns.map((column) => (
              <Column
                key={column}
                column={column}
                runs={board[column]}
                held={held}
                delivery={delivery}
                now={now}
                {...threads}
              />
            ))}
          </div>
        </div>
      </section>
      <div className="max-w-4xl min-w-0">
        <CallHistory />
      </div>
    </div>
  );
};

const PAGE = 50;
const columnTone: Record<RunColumn, StatusTone> = {
  ready: "neutral",
  running: "brand",
  waiting: "warning",
  ended: "neutral",
};

const Column = ({
  column,
  runs,
  held,
  delivery,
  now,
  ...threads
}: Threads & {
  column: RunColumn;
  runs: TaskRun[];
  held: ReadonlyMap<string, WorkClaim[]>;
  delivery: ReadonlyMap<
    string,
    { notices: NoticeRecord[]; messages: DirectedMessage[] }
  >;
  now: number;
}) => {
  const copy = useCopy(text);
  const title = useId();
  const [shown, setShown] = useState(PAGE);
  const hidden = runs.length - shown;
  return (
    <section
      aria-labelledby={title}
      className="grid min-w-0 grid-cols-[minmax(0,1fr)] gap-2 rounded-lg bg-raised/40 p-2"
    >
      <h3
        id={title}
        className="flex items-center gap-2 px-1 text-xs font-semibold"
      >
        <Dot tone={columnTone[column]} />
        {copy.columns[column]}{" "}
        <span className="ml-auto rounded bg-raised px-1.5 font-mono text-[11px] font-normal text-muted-foreground tabular">
          {runs.length}
        </span>
      </h3>
      {runs.length === 0 ? (
        <p className="rounded-md border border-dashed border-border px-3 py-4 text-center text-xs text-faint">
          {copy.emptyColumn}
        </p>
      ) : (
        <ul className="grid grid-cols-[minmax(0,1fr)] gap-2">
          {runs.slice(0, shown).map((run) => (
            <li key={run.id}>
              <RunCard
                run={run}
                claims={held.get(run.id) ?? []}
                notices={delivery.get(run.id)?.notices ?? []}
                messages={delivery.get(run.id)?.messages ?? []}
                now={now}
                {...threads}
              />
            </li>
          ))}
        </ul>
      )}
      {hidden > 0 && (
        <Button
          type="button"
          variant="outline"
          size="sm"
          className="justify-self-start"
          onClick={() => setShown(shown + PAGE)}
        >
          {copy.more(Math.min(hidden, PAGE))}
        </Button>
      )}
    </section>
  );
};

const RunCard = ({
  run,
  claims,
  notices,
  messages,
  now,
  beside,
  thread,
  showThread,
}: Threads & {
  run: TaskRun;
  claims: WorkClaim[];
  notices: NoticeRecord[];
  messages: DirectedMessage[];
  now: number;
}) => {
  const copy = useCopy(text);
  const { openThread } = useCopy(detailsCopy);
  const { locale } = useI18n();
  const stateOf = useRunState();
  const { runName } = useTask();
  const details = useId();
  const [open, setOpen] = useState(false);
  const working = isWorking(run);
  const picked = thread === run.id;
  const toggle = () => showThread(picked ? null : run.id);
  const work = claims
    .map((claim) => `${claim.resource_kind} ${claim.resource_key}`)
    .join(", ");
  const note = work
    ? copy.holds(work)
    : run.is_task_local_specialist && copy.specialist;
  return (
    <article
      className={cn(
        "relative grid min-w-0 grid-cols-[minmax(0,1fr)] gap-2 rounded-lg border border-border p-3 text-xs transition-colors",
        working ? "bg-surface" : "border-dashed bg-background/60",
        beside && "hover:border-border-strong",
        picked && "border-brand ring-1 ring-brand/40 hover:border-brand",
      )}
    >
      <div className="flex min-w-0 items-center gap-2">
        <EngineMark kind={run.engine_kind} />
        <h4 className="min-w-0 flex-1 text-[13px] font-semibold">
          <button
            type="button"
            aria-pressed={picked}
            onClick={toggle}
            className={cn(
              "block max-w-full truncate text-left",
              // With a place beside the board, the whole card is the button.
              beside && "after:absolute after:inset-0 after:rounded-lg",
            )}
          >
            {runName(run.id)}
          </button>
        </h4>
        <time
          dateTime={run.last_progress_at}
          title={formatDateTime(run.last_progress_at, locale)}
          className="shrink-0 text-[11px] text-faint"
        >
          {working
            ? formatRelative(run.last_progress_at, now, locale)
            : formatDateTime(run.last_progress_at, locale)}
        </time>
      </div>
      <div className="flex min-w-0 flex-wrap items-center gap-1.5">
        <StateBadge tone={runTone[run.phase]}>{stateOf(run)}</StateBadge>
        {working && run.stall_warned_at && (
          <StateBadge tone="warning">{copy.stalledBadge}</StateBadge>
        )}
        <Button
          type="button"
          variant="ghost"
          size="sm"
          aria-pressed={picked}
          title={openThread}
          className="relative z-10 -my-1 ml-auto aria-pressed:bg-raised aria-pressed:text-foreground"
          onClick={toggle}
        >
          <Activity aria-hidden />
          <span className={cn(beside && "sr-only")}>{openThread}</span>
        </Button>
      </div>
      {working && run.peer_wait && <PeerDependencies wait={run.peer_wait} />}
      <NoticeRows notices={notices} />
      {note && (
        <p className="text-muted-foreground [overflow-wrap:anywhere]">{note}</p>
      )}
      <Button
        type="button"
        variant="ghost"
        size="sm"
        aria-expanded={open}
        aria-controls={open ? details : undefined}
        className="relative z-10 -mx-2 -mb-1 justify-self-start text-muted-foreground"
        onClick={() => setOpen(!open)}
      >
        <ChevronRight
          aria-hidden
          className={cn(
            "transition-transform motion-reduce:transition-none",
            open && "rotate-90",
          )}
        />
        {copy.cardDetails}
      </Button>
      {/* A preview asks the server, so it waits until someone looks. The facts
          stand below their labels, because a card is as narrow as a phone. */}
      {open && (
        <div
          id={details}
          className="relative z-10 grid min-w-0 gap-3 border-t border-border pt-3 [&_dl]:grid-cols-[minmax(0,1fr)]"
        >
          <DirectedMessages entries={messages} />
          <CardDetails run={run} now={now} />
        </div>
      )}
    </article>
  );
};

const CardDetails = ({ run, now }: { run: TaskRun; now: number }) => {
  const copy = useCopy(text);
  const { locale } = useI18n();
  const engineName = useEngineName();
  const working = isWorking(run);
  return (
    <>
      {working && run.stall_warned_at && (
        <Notice tone="warning">
          {copy.stalled(formatRelative(run.stall_warned_at, now, locale))}
        </Notice>
      )}
      <Facts
        items={[
          [copy.engine, engineName(run.engine_kind)],
          [copy.version, run.agent_version, true],
          [copy.progress, formatDateTime(run.last_progress_at, locale), true],
        ]}
      />
      {scratchState(run) === "gap" && (
        <Notice tone="warning">{copy.gap}</Notice>
      )}
      {working && <LivePreviewPanel run={run.id} />}
      <TechnicalDetails run={run} />
    </>
  );
};

/** Where and how the Run is executed, which matters only for a diagnosis. */
export const TechnicalDetails = ({ run }: { run: TaskRun }) => {
  const copy = useCopy(text);
  const { locale } = useI18n();
  const facts: Fact[] = [[copy.run, run.id, true]];
  if (isWorking(run)) {
    facts.push([
      copy.worker,
      run.lease_holder_worker_id ?? copy.noWorker,
      true,
    ]);
    if (run.lease_expires_at)
      facts.push([
        copy.lease,
        formatDateTime(run.lease_expires_at, locale),
        true,
      ]);
    facts.push([copy.scratch, copy.scratchStates[scratchState(run)]]);
  }
  facts.push([copy.generation, run.execution_generation, true]);
  return (
    <Disclosure summary={copy.technical}>
      <Facts items={facts} />
    </Disclosure>
  );
};
