import type { TaskRun } from "../api/types";
import {
  Facts,
  Notice,
  Section,
  StateBadge,
  type Fact,
} from "../components/patterns";
import { formatDateTime, formatRelative } from "../format";
import { LivePreviewPanel } from "../live-preview/panel";
import { localized, useCopy, useI18n } from "../ui";
import { useNow } from "../use-now";
import { useTask } from "./context";
import { taskWords } from "./copy";
import { isWorking, runTone, scratchState, type ScratchState } from "./model";

const text = localized<{
  working: string;
  workingHelp: string;
  ended: string;
  specialist: string;
  progress: string;
  generation: string;
  worker: string;
  noWorker: string;
  lease: string;
  stalled: (time: string) => string;
  scratch: string;
  scratchStates: Record<ScratchState, string>;
  gap: string;
  version: string;
}>(
  {
    working: "Working on this Task",
    workingHelp:
      "Every participant is an equal peer that chooses its own work. The Goal judge only examines submissions.",
    ended: "No longer working",
    specialist: "Made for this Task",
    progress: "Last progress",
    generation: "Execution generation",
    worker: "Worker",
    noWorker: "None right now",
    lease: "Lease until",
    stalled: (time) =>
      `No new progress; warned ${time}. If that goes on, the Run gives its place back.`,
    scratch: "Scratch Space",
    scratchStates: {
      fresh: "Not saved yet",
      checkpointed: "Saved; a new Worker restores it",
      gap: "Restored with a gap",
    },
    gap: "A Worker was lost after the last saved copy of the private files. The Run goes on from that copy and knows that the files of its later steps are gone. Everything it published is intact.",
    version: "Agent version",
  },
  {
    working: "このタスクで作業中",
    workingHelp:
      "参加者はみな対等で、それぞれが自分で作業を選びます。ゴール判定者は提出物の検査だけを行います。",
    ended: "作業を終えた Run",
    specialist: "このタスク専用",
    progress: "最後の進捗",
    generation: "実行世代",
    worker: "Worker",
    noWorker: "割り当てなし",
    lease: "リース期限",
    stalled: (time) =>
      `新しい進捗がありません（${time}に警告）。この状態が続くと、Run は枠を返却します。`,
    scratch: "作業領域",
    scratchStates: {
      fresh: "まだ保存されていません",
      checkpointed: "保存済み（次の Worker が復元できます）",
      gap: "欠落のある状態で復元",
    },
    gap: "作業領域を最後に保存したあとで Worker が失われました。Run は保存済みの状態から再開し、その後の手順で作ったファイルが失われたことを把握しています。公開済みのものはすべて無事です。",
    version: "エージェントの版",
  },
);

/** Who works on the Task, who did, and how each of them is doing. */
export function RunsView() {
  const copy = useCopy(text);
  const { task } = useTask();
  const now = useNow(30_000);
  const working = task.runs.filter(isWorking);
  const ended = task.runs.filter((run) => !isWorking(run));
  return (
    <div className="grid max-w-4xl gap-6">
      {working.length > 0 && (
        <Section title={copy.working} description={copy.workingHelp}>
          {working.map((run) => (
            <RunCard key={run.id} run={run} now={now} />
          ))}
        </Section>
      )}
      {ended.length > 0 && (
        <Section title={copy.ended}>
          {ended.map((run) => (
            <RunCard key={run.id} run={run} now={now} />
          ))}
        </Section>
      )}
    </div>
  );
}

function RunCard({ run, now }: { run: TaskRun; now: number }) {
  const copy = useCopy(text);
  const words = useCopy(taskWords);
  const { locale } = useI18n();
  const { runName } = useTask();
  const working = isWorking(run);
  const scratch = scratchState(run);
  const facts: Fact[] = [
    [copy.version, run.agent_version, true],
    [
      copy.progress,
      working
        ? formatRelative(run.last_progress_at, now, locale)
        : formatDateTime(run.last_progress_at, locale),
      true,
    ],
  ];
  if (working)
    facts.push(
      [copy.worker, run.lease_holder_worker_id ?? copy.noWorker, true],
      ...(run.lease_expires_at
        ? [
            [
              copy.lease,
              formatDateTime(run.lease_expires_at, locale),
              true,
            ] as const,
          ]
        : []),
      [copy.scratch, copy.scratchStates[scratch]],
    );
  facts.push([copy.generation, run.execution_generation, true]);
  return (
    <article className="grid min-w-0 gap-3 rounded-lg border border-border bg-surface p-4">
      <header className="flex flex-wrap items-center gap-2">
        <h3 className="min-w-0 truncate text-[13px] font-semibold">
          {runName(run.id)}
        </h3>
        <StateBadge tone={runTone[run.phase]}>
          {words.phase[run.phase]}
        </StateBadge>
        {run.is_task_local_specialist && (
          <span className="text-xs text-faint">{copy.specialist}</span>
        )}
      </header>
      {working && run.stall_warned_at && (
        <Notice tone="warning">
          {copy.stalled(formatRelative(run.stall_warned_at, now, locale))}
        </Notice>
      )}
      <Facts items={facts} />
      {scratch === "gap" && <Notice tone="warning">{copy.gap}</Notice>}
      {working && <LivePreviewPanel run={run.id} />}
    </article>
  );
}
