import { useQuery } from "@tanstack/react-query";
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
    working: "Working on this Task",
    workingHelp:
      "Every participant is an equal peer that chooses its own work. The Goal judge only examines submissions.",
    ended: "No longer working",
    specialist: "Made for this Task",
    holds: (work) => `Holds ${work}`,
    engine: "Engine",
    version: "Agent version",
    progress: "Last progress",
    stalledBadge: "No new progress",
    stalled: (time) =>
      `No new progress; warned ${time}. If that goes on, the Run gives its place back.`,
    technical: "Technical details",
    generation: "Execution generation",
    worker: "Worker",
    noWorker: "None right now",
    lease: "Lease until",
    scratch: "Scratch Space",
    scratchStates: {
      fresh: "Not saved yet",
      checkpointed: "Saved; a new Worker restores it",
      gap: "Restored with a gap",
    },
    gap: "A Worker was lost after the last saved copy of the private files. The Run goes on from that copy and knows that the files of its later steps are gone. Everything it published is intact.",
    run: "Run ID",
    more: (count) => `Show ${count} more`,
  },
  {
    working: "このタスクで作業中",
    workingHelp:
      "参加者はみな対等で、それぞれが自分で作業を選びます。ゴール判定者は提出物の検査だけを行います。",
    ended: "作業を終えた Run",
    stalledBadge: "新しい進捗なし",
    specialist: "このタスク専用",
    holds: (work) => `担当中: ${work}`,
    engine: "エンジン",
    version: "エージェントの版",
    progress: "最後の進捗",
    stalled: (time) =>
      `新しい進捗がありません（${time}に警告）。この状態が続くと、Run は枠を返却します。`,
    technical: "技術的な詳細",
    generation: "実行世代",
    worker: "Worker",
    noWorker: "割り当てなし",
    lease: "リース期限",
    scratch: "作業領域",
    scratchStates: {
      fresh: "まだ保存されていません",
      checkpointed: "保存済み（次の Worker が復元できます）",
      gap: "欠落のある状態で復元",
    },
    gap: "作業領域を最後に保存したあとで Worker が失われました。Run は保存済みの状態から再開し、その後の手順で作ったファイルが失われたことを把握しています。公開済みのものはすべて無事です。",
    run: "Run ID",
    more: (count) => `さらに ${count} 件を表示`,
  },
);

/** Who works on the Task, who did, and how each of them is doing. */
export function RunsView() {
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
          <RunList runs={working} held={held} now={now} />
        </Section>
      )}
      {ended.length > 0 && (
        <Section title={copy.ended}>
          <RunList runs={ended} held={held} now={now} />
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
}: {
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
            toggle={() => setOpened(run.id === opened ? undefined : run.id)}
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
}: {
  run: TaskRun;
  claims: WorkClaim[];
  now: number;
  open: boolean;
  toggle: () => void;
}) {
  const copy = useCopy(text);
  const { locale } = useI18n();
  const stateOf = useRunState();
  const engineName = useEngineName();
  const { runName, engineOf } = useTask();
  const working = isWorking(run);
  const work = claims
    .map((claim) => `${claim.resource_kind} ${claim.resource_key}`)
    .join(", ");
  return (
    <FoldRow
      name={runName(run.id)}
      mark={
        <EngineMark
          kind={run.engine_kind}
          provider={engineOf(run.id)?.provider}
          className="size-4 shrink-0"
        />
      }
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
