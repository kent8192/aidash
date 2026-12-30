import { useQuery } from "@tanstack/react-query";
import { Activity } from "lucide-react";
import { useMemo, useState } from "react";
import { EngineMark, useEngineName } from "../agents/engine-mark";
import { queries } from "../api/queries";
import type { TaskRun, WorkClaim } from "../api/types";
import { CallHistory } from "../approvals/call-history";
import { FoldRow } from "../components/fold-row";
import {
  Disclosure,
  Facts,
  Notice,
  RowList,
  Section,
  StateBadge,
  type Fact,
} from "../components/patterns";
import { Button } from "../components/ui/button";
import { formatDateTime, formatRelative } from "../format";
import { LivePreviewPanel } from "../live-preview/panel";
import { localized, useCopy, useI18n } from "../ui";
import { useNow } from "../use-now";
import { useWorkspace } from "../workspaces/context";
import { heldClaims } from "./claims-model";
import { useTask } from "./context";
import { useRunState } from "./copy";
import { detailsCopy } from "./graph/details-copy";
import { isWorking, runTone, scratchState, type ScratchState } from "./model";

const text = localized<{
  working: string;
  workingHelp: string;
  ended: string;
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
    working: "Active Runs",
    workingHelp:
      "Participants collaborate as equal peers and self-select work. The Goal Judge evaluates submissions independently.",
    ended: "Completed & retired Runs",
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
    working: "稼働中の Run",
    workingHelp:
      "参加者は全員対等に自律協調します。ゴール判定は提出された完了候補の検証のみを行います。",
    ended: "終了済みの Run",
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
  /** Whether a thread has a place beside the list. */
  beside: boolean;
  /** The Run whose thread is shown. */
  thread: string | null;
  showThread: (run: string | null) => void;
};

/** Who works on the Task, who did, and how each of them is doing. */
export function RunsView(threads: Threads) {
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
  const working = task.runs.filter(isWorking);
  const ended = task.runs.filter((run) => !isWorking(run));
  return (
    <div className="grid max-w-4xl grid-cols-[minmax(0,1fr)] gap-6">
      {working.length > 0 && (
        <Section title={copy.working} description={copy.workingHelp}>
          <RunList runs={working} held={held} now={now} {...threads} />
        </Section>
      )}
      {ended.length > 0 && (
        <Section title={copy.ended}>
          <RunList runs={ended} held={held} now={now} {...threads} />
        </Section>
      )}
      <CallHistory />
    </div>
  );
}

const PAGE = 50;

function RunList({
  runs,
  held,
  now,
  ...threads
}: Threads & {
  runs: TaskRun[];
  held: ReadonlyMap<string, WorkClaim[]>;
  now: number;
}) {
  const copy = useCopy(text);
  const [shown, setShown] = useState(PAGE);
  const [opened, setOpened] = useState<string>();
  const hidden = runs.length - shown;
  return (
    <>
      <RowList>
        {runs.slice(0, shown).map((run) => (
          <RunRow
            key={run.id}
            run={run}
            claims={held.get(run.id) ?? []}
            now={now}
            open={run.id === opened}
            toggle={() => {
              const opens = run.id !== opened;
              setOpened(opens ? run.id : undefined);
              // Without a place beside, it would cover what was just opened.
              if (opens && threads.beside) threads.showThread(run.id);
            }}
            {...threads}
          />
        ))}
      </RowList>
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
    </>
  );
}

function RunRow({
  run,
  claims,
  now,
  open,
  toggle,
  thread,
  showThread,
}: Threads & {
  run: TaskRun;
  claims: WorkClaim[];
  now: number;
  open: boolean;
  toggle: () => void;
}) {
  const copy = useCopy(text);
  const { openThread } = useCopy(detailsCopy);
  const { locale } = useI18n();
  const stateOf = useRunState();
  const engineName = useEngineName();
  const { runName } = useTask();
  const working = isWorking(run);
  const work = claims
    .map((claim) => `${claim.resource_kind} ${claim.resource_key}`)
    .join(", ");
  return (
    <FoldRow
      name={runName(run.id)}
      mark={<EngineMark kind={run.engine_kind} />}
      aside={
        working
          ? formatRelative(run.last_progress_at, now, locale)
          : formatDateTime(run.last_progress_at, locale)
      }
      badges={
        <>
          <StateBadge tone={runTone[run.phase]}>{stateOf(run)}</StateBadge>
          {working && run.stall_warned_at && (
            <StateBadge tone="warning">{copy.stalledBadge}</StateBadge>
          )}
        </>
      }
      note={
        work
          ? copy.holds(work)
          : run.is_task_local_specialist
            ? copy.specialist
            : undefined
      }
      end={
        <Button
          type="button"
          variant="ghost"
          size="sm"
          aria-pressed={thread === run.id}
          title={openThread}
          className="aria-pressed:bg-raised aria-pressed:text-foreground"
          onClick={() => showThread(thread === run.id ? null : run.id)}
        >
          <Activity aria-hidden />
          <span className="max-lg:sr-only">{openThread}</span>
        </Button>
      }
      open={open}
      toggle={toggle}
    >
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
    </FoldRow>
  );
}

/** Where and how the Run is executed, which matters only for a diagnosis. */
export function TechnicalDetails({ run }: { run: TaskRun }) {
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
}
