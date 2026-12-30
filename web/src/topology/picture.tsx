import { JudgmentDetails } from "../judgment-activity";
import { FoldPolicy } from "./fold-policy";
import type { ReactNode } from "react";
import { useState } from "react";
import { Layers } from "lucide-react";
import { useI18n } from "../ui";
import type {
  ManifestEntry,
  MemberState,
  MigrationRecord,
  QueueLimit,
  Snapshot,
  WorkPiece,
  WorkQueueSummary,
} from "./api";
import {
  backFor,
  effectiveControl,
  memberKind,
  wakeName,
  type DocumentDuty,
  type Link,
  type Member,
  type Topology,
} from "./document";
import { TopologyGraph } from "./graph";
import { migrationVisualLinks, resolveSelectedPiece } from "./migration";
import { MigrationHistorySection, MigrationModeBadge } from "./migration-panel";
import {
  countFollowUps,
  countJudgmentHolds,
  deliveryCountLabels,
  formatFollowUpState,
  formatWaveLabel,
  itemJoinParticipants,
  itemJudgmentState,
  latestEvidenceCheck,
  queueWaitReason,
  resolveSelectedItem,
  resolveSelectedQueue,
  sortedItemHistory,
  summarizeDeliveries,
  summarizeItemDeliveries,
  translateItemLabel,
  waitsOutOutage,
} from "./work-queue-view";
const memberRef = (p: Member) =>
  "node" in p
    ? p.agent
      ? `${p.node} · ${p.agent}`
      : p.node
    : "agent" in p
      ? p.agent
      : "external_agent" in p
        ? p.external_agent
        : p.person;
const threadUrl = (id: string) =>
  "/collaboration?" + new URLSearchParams({ channel: id });
const dutyUrl = (id: string) =>
  "/settings?" + new URLSearchParams({ view: "schedules", duty: id });
function cost(value: number | null | undefined) {
  return value == null
    ? "—"
    : (value / 1e9).toLocaleString(undefined, { maximumFractionDigits: 9 });
}
function Facts({ p, state }: { p: Member; state?: MemberState }) {
  const { t } = useI18n();
  if ("node" in p)
    return (
      <>
        {state && t(state.state)} · {state?.result ?? "—"}
      </>
    );
  return (
    <>
      {state && t(state.state)}{" "}
      {state?.current_work && (
        <>
          · {state.current_work.title} ({t(state.current_work.status)})
        </>
      )}{" "}
      · {t("topCost")} {cost(state?.cost_nanocredits)}{" "}
      {state?.open_questions != null && (
        <>
          · {t("kanbanQuestions")} {state.open_questions}
        </>
      )}
    </>
  );
}
function formatThreadTraffic(thread: Link, t: (key: string) => string) {
  return (["ask", "pass"] as const)
    .flatMap((k) =>
      thread[k].map((pair) => {
        const back = k === "pass" ? backFor(thread, pair) : undefined;
        const direction =
          t(k === "ask" ? "topAsk" : "topPass") + " " + pair.join(" → ");
        if (!back) return direction;
        const rounds =
          back.rounds == null ? t("topUnbounded") : `×${back.rounds}`;
        const control = t(
          effectiveControl(back) === "fixed" ? "topFixed" : "topBreakContinue",
        );
        return `${direction} (${t("topBackPass")} · ${rounds} · ${control})`;
      }),
    )
    .join(" · ");
}
function WorkQueueBadge({
  queue,
  summary,
  selected,
  onClick,
}: {
  queue: string;
  summary?: WorkQueueSummary;
  selected: boolean;
  onClick: () => void;
}) {
  const { t } = useI18n();
  const deliveryLabels = deliveryCountLabels(
    summarizeDeliveries(summary?.items),
    t,
  );
  const followUpCount = countFollowUps(summary?.items);
  const judgmentHoldCount = summary ? countJudgmentHolds(summary.items) : 0;
  const profileHolds = summary?.profile_holds ?? [];
  const hasSignInHold =
    !!summary?.sign_in_hold ||
    profileHolds.some((hold) => hold.kind === "sign_in");
  const hasApiKeyHold = profileHolds.some((hold) => hold.kind === "api_key");
  const hasOutageHold = waitsOutOutage(summary);
  const needsReconciliation =
    summary?.items.filter((item) => item.status === "needs_reconciliation")
      .length ?? 0;
  const hasHold =
    summary?.circuit_broken ||
    hasSignInHold ||
    hasApiKeyHold ||
    hasOutageHold ||
    needsReconciliation > 0 ||
    profileHolds.length > 0 ||
    !!summary?.capacity_waiting ||
    judgmentHoldCount > 0;
  return (
    <button
      type="button"
      onClick={onClick}
      aria-pressed={selected}
      className={
        "relative z-10 ml-1 inline-flex flex-wrap items-center gap-1 rounded border px-1.5 py-0.5 text-[11px] font-medium " +
        (selected
          ? "border-primary bg-primary/10 text-primary"
          : hasHold ||
              (summary?.failed ?? 0) > 0 ||
              (summary?.fold_conflicts ?? 0) > 0
            ? "border-destructive/60 bg-destructive/10 text-destructive"
            : "border-border bg-surface text-foreground hover:border-primary")
      }
    >
      <Layers size={12} />
      <span>
        {t("workQueue")}: {queue}
      </span>
      {summary && (
        <>
          <span>
            · {summary.completed}/{summary.total}
          </span>
          {summary.running > 0 && (
            <span>
              · {t("wqRunning")} {summary.running}
            </span>
          )}
          {summary.failed > 0 && (
            <span>
              · {t("wqFailed")} {summary.failed}
            </span>
          )}
          {summary.fold_conflicts > 0 && (
            <span>
              · {t("wqFoldConflicts")} {summary.fold_conflicts}
            </span>
          )}
          <span>
            · {t("wqConcurrency")} {summary.current_concurrency}
            {summary.max_concurrency != null
              ? `/${summary.max_concurrency}`
              : ""}
          </span>
          {deliveryLabels.map((label) => (
            <span key={label}>· {label}</span>
          ))}
          {followUpCount > 0 && (
            <span>
              · {t("wqFollowUps")} {followUpCount}
            </span>
          )}
          {summary.evidence_gates_retired && (
            <span>· {t("wqEvidenceGatesRetired")}</span>
          )}
          {summary.capacity_waiting && <span>· {t("wqCapacityWaiting")}</span>}
          {judgmentHoldCount > 0 && (
            <span>
              · {t("wqJudgmentHold")} {judgmentHoldCount}
            </span>
          )}
          {summary.circuit_broken && <span>· {t("wqCircuitBroken")}</span>}
          {hasSignInHold && <span>· {t("wqSignInRequired")}</span>}
          {hasApiKeyHold && <span>· {t("wqApiKeyRequired")}</span>}
          {hasOutageHold && <span>· {t("wqOutage")}</span>}
          {needsReconciliation > 0 && (
            <span>
              · {t("wqNeedsReconciliation")} {needsReconciliation}
            </span>
          )}
        </>
      )}
    </button>
  );
}
function WorkQueueItemDetails({
  item,
  topologyRevision,
  evidenceGatesRetired,
}: {
  item: ManifestEntry;
  topologyRevision?: number;
  evidenceGatesRetired?: boolean;
}) {
  const { t } = useI18n();
  const participantMap = new Map(
    (item.participants ?? []).map((participant) => [
      participant.id,
      participant,
    ]),
  );
  const history = sortedItemHistory(item.history);
  const joins = item.topology ? itemJoinParticipants(item.topology) : [];
  const judgmentState = itemJudgmentState(item);
  const evidenceCheck = latestEvidenceCheck(item);
  return (
    <div
      role="region"
      aria-label={`${t("wqItemDetails")} · ${item.item_id}`}
      className="mt-2 space-y-2 rounded border bg-muted/20 p-2 text-xs"
    >
      <div className="space-y-1">
        <p className="font-medium">{t("wqItemOutputs")}</p>
        <p className="text-muted-foreground">
          {t("wqWave")}: {formatWaveLabel(item.wave, item.wave_name)}
          {item.revision != null &&
            ` · ${t("wqRevision")} ${item.revision}${
              topologyRevision != null && item.revision !== topologyRevision
                ? ` (${t("wqPinnedRevision")})`
                : ""
            }`}
          {item.attempts != null && ` · ${t("wqAttempts")}: ${item.attempts}`}
          {item.child_task_id &&
            ` · ${t("wqChildTask")}: ${item.child_task_id}`}
        </p>
        <p className="text-muted-foreground">
          {t("wqOutputDir")}: <code>{item.output_dir}</code>
        </p>
        {item.wait_reason && (
          <p>
            {t("wqWaitReason")}: {queueWaitReason(t, item.wait_reason)}
          </p>
        )}
        {judgmentState?.status === "held" && (
          <p className="text-destructive">
            {t("wqJudgmentHold")}
            {judgmentState.holdEvent.reason &&
              `: ${judgmentState.holdEvent.reason}`}
          </p>
        )}
        {judgmentState?.status === "resumed" && (
          <p className="text-primary">
            {t("wqJudgmentResumed")}
            {judgmentState.resumedEvent.reason &&
              `: ${judgmentState.resumedEvent.reason}`}
          </p>
        )}
        {evidenceCheck && (
          <p className="text-muted-foreground">
            {t("wqEvidenceVerification")}:{" "}
            {evidenceCheck.reason ?? t("wqOp_evidence_checked")}
          </p>
        )}
        {item.summary && <p>{item.summary}</p>}
        {item.error && <p className="text-destructive">{item.error}</p>}
        {item.acp?.saved_files && item.acp.saved_files.length > 0 && (
          <ul
            aria-label={`${t("wqSavedFiles")} · ${item.item_id}`}
            className="space-y-0.5 text-muted-foreground"
          >
            {item.acp.saved_files.map((file) => (
              <li key={file.path} className="font-mono">
                {file.path} ({file.bytes} B · {file.sha256.slice(0, 12)})
              </li>
            ))}
          </ul>
        )}
      </div>
      {item.deliveries && item.deliveries.length > 0 && (
        <div className="space-y-1">
          <p className="font-medium">{t("wqItemDeliveries")}</p>
          <ul
            aria-label={`${t("wqItemDeliveries")} · ${item.item_id}`}
            className="space-y-1"
          >
            {item.deliveries.map((delivery, index) => (
              <li
                key={`${delivery.recipient}-${index}`}
                className="flex flex-wrap items-center gap-1.5"
              >
                <strong className="font-mono">{delivery.recipient}</strong>
                <span className="rounded border px-1">
                  {translateItemLabel(t, "wqDeliveryState_", delivery.state)}
                </span>
                <span className="font-mono text-muted-foreground">
                  {t("wqDeliveryVersion")} {delivery.version}
                </span>
                {!evidenceGatesRetired && (
                  <span className="rounded border px-1 text-muted-foreground">
                    {t("wqEvidence")}:{" "}
                    {translateItemLabel(t, "wqEvidence_", delivery.evidence)}
                  </span>
                )}
                {delivery.reason?.trim() && (
                  <span className="text-muted-foreground">
                    · {t("wqDeliveryReason")}:{" "}
                    {translateItemLabel(
                      t,
                      "wqDeliveryReason_",
                      delivery.reason.trim(),
                    )}
                  </span>
                )}
              </li>
            ))}
          </ul>
        </div>
      )}
      {item.follow_ups && item.follow_ups.length > 0 && (
        <div className="space-y-1">
          <p className="font-medium">{t("wqItemFollowUps")}</p>
          <ul
            aria-label={`${t("wqItemFollowUps")} · ${item.item_id}`}
            className="space-y-1"
          >
            {item.follow_ups.map((followUp) => (
              <li
                key={followUp.request_id}
                className="flex flex-wrap items-center gap-1.5"
              >
                <span className="font-mono text-muted-foreground">
                  {followUp.request_id}
                </span>
                <span>
                  {followUp.requester} → {followUp.producer}
                </span>
                <span className="rounded border px-1">
                  {formatFollowUpState(followUp.state, t)}
                </span>
                <span className="font-mono text-muted-foreground">
                  {t("wqFollowUpOriginal")}: {followUp.original_deliverable}
                </span>
                {followUp.additions && followUp.additions.length > 0 && (
                  <span className="font-mono text-primary">
                    · {t("wqFollowUpAdditions")}:{" "}
                    {followUp.additions.join(", ")}
                  </span>
                )}
                <span className="text-muted-foreground">
                  · {t("wqFollowUpDeadline")}: {followUp.deadline}
                </span>
              </li>
            ))}
          </ul>
        </div>
      )}
      {item.participants && item.participants.length > 0 && (
        <div className="space-y-1">
          <p className="font-medium">{t("wqItemParticipants")}</p>
          <ul
            aria-label={`${t("wqItemParticipants")} · ${item.item_id}`}
            className="space-y-1"
          >
            {item.participants.map((participant) => (
              <li key={participant.id} className="flex flex-wrap gap-2">
                <strong className="font-mono">{participant.id}</strong>
                <span className="rounded border px-1">
                  {translateItemLabel(t, "wqStatus_", participant.status)}
                </span>
                {participant.task_id && (
                  <span className="font-mono text-muted-foreground">
                    {participant.task_id}
                  </span>
                )}
                {participant.wait_reason && (
                  <span className="text-muted-foreground">
                    {t("wqWaitReason")}:{" "}
                    {queueWaitReason(t, participant.wait_reason)}
                  </span>
                )}
              </li>
            ))}
          </ul>
        </div>
      )}
      {item.topology && (
        <div className="space-y-1">
          <p className="font-medium">
            {t("wqItemTopology")}
            {item.revision != null && ` (${t("wqRevision")} ${item.revision})`}
          </p>
          <TopologyGraph
            doc={item.topology}
            selectMember={() => {}}
            selectThread={() => {}}
            queueBadge={(queue) => (
              <span className="text-[11px] font-medium text-muted-foreground">
                {t("workQueue")}: {queue}
              </span>
            )}
            memberFacts={(id) => {
              const member = participantMap.get(id);
              return (
                member && (
                  <>
                    <small>
                      {translateItemLabel(t, "wqStatus_", member.status)}
                    </small>
                    {member.wait_reason && (
                      <span>{queueWaitReason(t, member.wait_reason)}</span>
                    )}
                  </>
                )
              );
            }}
          />
          {(item.topology.threads.length > 0 || joins.length > 0) && (
            <div className="space-y-0.5 text-muted-foreground">
              {item.topology.threads.map((thread) => {
                const traffic = formatThreadTraffic(thread, t);
                return (
                  <p key={thread.id}>
                    <span className="font-medium text-foreground">
                      {thread.id}
                    </span>{" "}
                    {traffic && `· ${traffic}`}
                  </p>
                );
              })}
              {joins.length > 0 && (
                <p>
                  {t("wqJoins")}: {joins.join(", ")}
                </p>
              )}
            </div>
          )}
        </div>
      )}
      {history.length > 0 && (
        <div className="space-y-1">
          <p className="font-medium">{t("wqItemHistory")}</p>
          <ol
            aria-label={`${t("wqItemHistory")} · ${item.item_id}`}
            className="space-y-1"
          >
            {history.map((entry) => (
              <li
                key={entry.seq}
                className="flex flex-wrap items-center gap-1.5"
              >
                <span className="font-mono text-muted-foreground">
                  #{entry.seq}
                </span>
                <span className="rounded border px-1">
                  {translateItemLabel(t, "wqOp_", entry.operation)}
                </span>
                {(entry.from || entry.to) && (
                  <span>
                    {entry.from && entry.to
                      ? `${entry.from} → ${entry.to}`
                      : (entry.from ?? entry.to)}
                  </span>
                )}
                {entry.thread && (
                  <span className="text-muted-foreground">
                    · {entry.thread}
                  </span>
                )}
                {entry.round != null && (
                  <span className="text-muted-foreground">
                    · {t("wqRound")} {entry.round}
                  </span>
                )}
                {entry.request_id && (
                  <span className="font-mono text-muted-foreground">
                    · {t("wqRequestId")}: {entry.request_id}
                  </span>
                )}
                <JudgmentDetails activity={entry.judgment_run} />
                {entry.reason && (
                  <span className="text-muted-foreground">
                    · {entry.reason}
                  </span>
                )}
              </li>
            ))}
          </ol>
        </div>
      )}
    </div>
  );
}
/** The Duties a team works with (#1659). Each opens on the Duties page. */
function DutyList({
  duties,
  held,
  changed,
}: {
  duties: DocumentDuty[];
  held: { id: string; duty_id: string }[];
  changed: string[];
}) {
  const { t } = useI18n();
  return (
    <ul aria-label={t("topDuties")} className="divide-y rounded border">
      {duties.map((duty) => {
        const target =
          duty.kind === "standing"
            ? duty.duty
            : held.find((entry) => entry.id === duty.id)?.duty_id;
        return (
          <li
            key={duty.id}
            className={
              "space-y-1 p-2 text-sm" +
              (changed.includes("duty/" + duty.id) ? " bg-accent" : "")
            }
          >
            <p>
              <strong>{duty.id}</strong> ·{" "}
              {t(duty.kind === "seat" ? "topDutySeat" : "topStandingDuty")}
              {duty.kind === "seat" && " · " + duty.duty.title}{" "}
              {target && (
                <a className="underline" href={dutyUrl(target)}>
                  {t("topOpenDuty")}
                </a>
              )}
              {duty.kind === "standing" && !duty.duty && t("topDutyNotChosen")}
            </p>
            <p>{duty.why}</p>
            {duty.kind === "seat" && (
              <p className="whitespace-pre-wrap text-muted-foreground">
                {duty.duty.mission}
              </p>
            )}
            {duty.kind === "standing" && duty.description && (
              <p className="text-muted-foreground">{duty.description}</p>
            )}
            {duty.wait && (
              <p>
                <strong>{t("planDutyCondition")}</strong> {duty.wait.condition}
              </p>
            )}
            {duty.kind === "standing" && duty.send_result && (
              <p>{t("topDutySendsResult")}</p>
            )}
          </li>
        );
      })}
    </ul>
  );
}
type Props = {
  doc: Topology;
  heldDuties?: { id: string; duty_id: string }[];
  topologyRevision?: number;
  states?: MemberState[];
  workQueues?: WorkQueueSummary[];
  queueLimits?: QueueLimit[];
  threadIds?: Record<string, string>;
  migrations?: MigrationRecord[];
  workPieces?: WorkPiece[];
  laneHistory?: (id: string) => ReactNode;
  changed?: string[];
};
export function TopologyPicture({
  doc,
  topologyRevision,
  states = [],
  workQueues = [],
  queueLimits = [],
  threadIds = {},
  migrations = [],
  workPieces = [],
  changed = [],
  heldDuties = [],
  laneHistory,
}: Props) {
  const { t } = useI18n();
  const [selected, select] = useState("");
  const [selectedLink, selectLink] = useState("");
  const [selectedQueue, selectQueue] = useState("");
  const [selectedItemId, selectItem] = useState("");
  const [selectedPieceId, selectPiece] = useState("");
  const resolvedPieceId = resolveSelectedPiece(
    selectedPieceId,
    workPieces,
    migrations,
  );
  const migrationLinks = migrationVisualLinks(
    doc,
    workPieces,
    migrations,
    resolvedPieceId || undefined,
  );
  const state = new Map(states.map((p) => [p.id, p]));
  const queueMap = new Map(workQueues.map((q) => [q.queue, q]));
  const p = doc.participants.find((p) => p.id === selected);
  const detail = doc.threads.find((l) => l.id === selectedLink);
  const resolvedQueue = resolveSelectedQueue(selectedQueue, doc, workQueues);
  const queueSummary = resolvedQueue?.summary;
  const queueConfig = resolvedQueue?.config;
  const queueLimit = resolvedQueue
    ? queueLimits.find((limit) => limit.queue === selectedQueue)
    : undefined;
  const queueDeliveryLabels = deliveryCountLabels(
    summarizeDeliveries(queueSummary?.items),
    t,
  );
  const judgmentHoldCount = queueSummary
    ? countJudgmentHolds(queueSummary.items)
    : 0;
  const expandedItem = resolveSelectedItem(selectedItemId, queueSummary);
  const choose = (id: string) => {
    select(id);
    selectLink("");
    selectQueue("");
    selectItem("");
  };
  const link = (id: string) => {
    selectLink(id);
    select("");
    selectQueue("");
    selectItem("");
  };
  const chooseQueue = (queue: string) => {
    selectQueue((prev) => (prev === queue ? "" : queue));
    select("");
    selectLink("");
    selectItem("");
  };
  const threadList = (id: string) =>
    doc.threads.filter((l) => l.participants.includes(id));
  return (
    <div className="space-y-3">
      <TopologyGraph
        doc={doc}
        changed={changed}
        migrationLinks={migrationLinks}
        selectMember={choose}
        selectThread={link}
        queueBadge={(queue) => (
          <WorkQueueBadge
            queue={queue}
            summary={queueMap.get(queue)}
            selected={selectedQueue === queue}
            onClick={() => chooseQueue(queue)}
          />
        )}
        memberFacts={(id) => {
          const live = state.get(id);
          const isNode = doc.participants.some(
            (member) => member.id === id && "node" in member,
          );
          return (
            live && (
              <>
                <small>{t(live.state)}</small>
                {!isNode && live.current_work && (
                  <span>{live.current_work.title}</span>
                )}
                {!isNode && !!live.open_questions && (
                  <span>
                    {t("kanbanQuestions")} {live.open_questions}
                  </span>
                )}
              </>
            )
          );
        }}
      />
      <p
        className={
          changed.includes("entry_exit")
            ? "rounded bg-accent p-1 text-xs"
            : "text-xs"
        }
      >
        {t("topPoints")} · {doc.why_entry_exit}
      </p>
      <ul className="space-y-1 text-sm">
        {doc.threads.map((l) => (
          <li
            key={l.id}
            className={
              changed.includes("thread/" + l.id)
                ? "rounded bg-accent px-1"
                : undefined
            }
          >
            <button className="underline" onClick={() => link(l.id)}>
              {l.id}
            </button>{" "}
            · {l.why}{" "}
            {threadIds[l.id] && (
              <a className="underline" href={threadUrl(threadIds[l.id])}>
                {t("topOpenThread")}
              </a>
            )}{" "}
            <small>{formatThreadTraffic(l, t)}</small>
          </li>
        ))}
      </ul>
      {detail && (
        <p>
          {detail.id} · {detail.why} · {t("topWriters")}{" "}
          {detail.writers.join(", ")} {detail.wake && wakeName(detail.wake)}
        </p>
      )}
      {p && (
        <section className="rounded border p-3">
          <h3>
            {p.id} · {t(memberKind(p))}
          </h3>
          <Facts p={p} state={state.get(p.id)} />
          <p className="text-xs text-muted-foreground">
            {t("reference")} · {memberRef(p)}
          </p>
          <p>{p.why}</p>
          {!("node" in p) && (
            <p>
              {threadList(p.id).map((l) => (
                <button
                  className="mr-2 underline"
                  key={l.id}
                  onClick={() => link(l.id)}
                >
                  {l.id}
                </button>
              ))}
            </p>
          )}
        </section>
      )}
      {resolvedQueue && (
        <section
          aria-label={t("workQueue") + " · " + selectedQueue}
          className="space-y-2 rounded border p-3 text-sm"
        >
          <div className="flex flex-wrap items-center justify-between gap-2">
            <h3 className="font-semibold">
              {t("workQueue")} · {selectedQueue}
              {queueSummary?.current_wave &&
                ` · ${t("wqWave")} ${queueSummary.current_wave}`}
            </h3>
            <button
              type="button"
              className="rounded border px-2 py-0.5 text-xs"
              onClick={() => chooseQueue("")}
            >
              {t("close")}
            </button>
          </div>
          {queueConfig && (
            <>
              <p className="text-xs text-muted-foreground">{queueConfig.why}</p>
              <p className="text-xs text-muted-foreground">
                {t("topCompletionCriteria")}: {queueConfig.completion_criteria}
              </p>
              <FoldPolicy policy={queueConfig.fold_verification} />
            </>
          )}
          {queueLimit && (
            <p className="text-xs text-muted-foreground">
              {t("topMaxConcurrency")}: {queueLimit.max_concurrency} ·{" "}
              {t("topWhyLimit")}: {queueLimit.why_limit} · {t("topLimitSetBy")}{" "}
              {queueLimit.updated_by}
            </p>
          )}
          {queueSummary && (
            <p className="text-xs">
              {t("wqCompleted")} {queueSummary.completed}/{queueSummary.total} ·{" "}
              {t("wqRunning")} {queueSummary.running} · {t("pending")}{" "}
              {queueSummary.pending} · {t("wqFailed")} {queueSummary.failed}
              {queueSummary.fold_conflicts > 0 &&
                ` · ${t("wqFoldConflicts")} ${queueSummary.fold_conflicts}`}
              {queueSummary.cancelled > 0 &&
                ` · ${t("wqCancelled")} ${queueSummary.cancelled}`}{" "}
              · {t("wqConcurrency")} {queueSummary.current_concurrency}
              {queueSummary.max_concurrency != null
                ? `/${queueSummary.max_concurrency}`
                : ""}
            </p>
          )}
          {queueSummary && queueDeliveryLabels.length > 0 && (
            <p className="text-xs">{queueDeliveryLabels.join(" · ")}</p>
          )}
          {queueSummary?.evidence_gates_retired && (
            <p className="text-xs text-muted-foreground">
              {t("wqEvidenceGatesRetired")}
            </p>
          )}
          {queueSummary?.capacity_waiting && (
            <p className="text-xs text-destructive" role="status">
              {t("wqCapacityWaiting")}
            </p>
          )}
          {judgmentHoldCount > 0 && (
            <p className="text-xs text-destructive" role="status">
              {t("wqJudgmentHold")}: {judgmentHoldCount}
            </p>
          )}
          {queueSummary?.breaker_hold ? (
            <p className="text-xs text-destructive" role="alert">
              {t("wqBreakerHold")} · {queueSummary.breaker_hold.reason} ·{" "}
              {t("wqBreakerHeldItems")}:{" "}
              {queueSummary.breaker_hold.failed_items.join(", ")} ·{" "}
              {queueSummary.breaker_hold.person_required
                ? t("wqBreakerPersonRequired")
                : t("wqBreakerConductorResumes").replace(
                    "{count}",
                    String(queueSummary.breaker_hold.conductor_resumes_left),
                  )}
            </p>
          ) : (
            queueSummary?.circuit_broken && (
              <p className="text-xs text-destructive" role="alert">
                {t("wqCircuitBroken")}
              </p>
            )
          )}
          {queueSummary?.profile_holds &&
            queueSummary.profile_holds.length > 0 && (
              <ul
                aria-label={t("wqProfileHolds")}
                className="space-y-1 text-xs text-destructive"
              >
                {queueSummary.profile_holds.map((hold) => {
                  const label =
                    hold.kind === "sign_in"
                      ? t("wqSignInRequired")
                      : hold.kind === "api_key"
                        ? t("wqApiKeyRequired")
                        : t("wqOutage");
                  return (
                    <li
                      key={`${hold.hold_id}-${hold.kind}-${hold.hold_generation}`}
                      role="alert"
                    >
                      {label} · {hold.profile.harness} (
                      {hold.profile.requester_subject} · g{hold.hold_generation}
                      ): {hold.reason}
                      {hold.resets_at && ` (${hold.resets_at})`}
                      {hold.expired && ` · ${t("wqHoldExpired")}`}
                    </li>
                  );
                })}
              </ul>
            )}
          {(!queueSummary?.profile_holds ||
            queueSummary.profile_holds.length === 0) &&
            queueSummary?.sign_in_hold && (
              <p className="text-xs text-destructive" role="alert">
                {t("wqSignInRequired")} ·{" "}
                {queueSummary.sign_in_hold.profile.harness} (
                {queueSummary.sign_in_hold.request_id})
              </p>
            )}
          {(!queueSummary?.profile_holds ||
            queueSummary.profile_holds.length === 0) &&
            queueSummary?.outage_hold && (
              <p className="text-xs text-destructive" role="alert">
                {t("wqOutage")} · {queueSummary.outage_hold.dependency_scope}:{" "}
                {queueSummary.outage_hold.reason}
                {queueSummary.outage_hold.reset_at &&
                  ` (${queueSummary.outage_hold.reset_at})`}
              </p>
            )}
          {!queueSummary || !queueSummary.items.length ? (
            <p className="text-xs text-muted-foreground">{t("wqNoItems")}</p>
          ) : (
            <ul aria-label={t("wqItems")} className="divide-y rounded border">
              {queueSummary.items.map((item) => {
                const isSelected = expandedItem?.item_id === item.item_id;
                const itemDeliveryLabels = deliveryCountLabels(
                  summarizeItemDeliveries(item.deliveries),
                  t,
                );
                const judgmentState = itemJudgmentState(item);
                const evidenceCheck = latestEvidenceCheck(item);
                return (
                  <li key={item.item_id} className="space-y-1 p-2 text-xs">
                    <div className="flex flex-wrap items-center gap-2">
                      <strong className="font-mono">{item.item_id}</strong>
                      <span>
                        {t("wqWave")}:{" "}
                        {formatWaveLabel(item.wave, item.wave_name)}
                      </span>
                      <span className="rounded border px-1 py-0.5">
                        {translateItemLabel(t, "wqStatus_", item.status)}
                      </span>
                      {judgmentState?.status === "held" && (
                        <span className="rounded border border-destructive/60 bg-destructive/10 px-1 py-0.5 text-destructive">
                          {t("wqJudgmentHold")}
                        </span>
                      )}
                      {judgmentState?.status === "resumed" && (
                        <span className="rounded border border-primary/40 bg-primary/10 px-1 py-0.5 text-primary">
                          {t("wqJudgmentResumed")}
                        </span>
                      )}
                      {item.attempts != null && (
                        <span>
                          {t("wqAttempts")}: {item.attempts}
                        </span>
                      )}
                      {item.revision != null && (
                        <span>
                          {t("wqRevision")} {item.revision}
                          {topologyRevision != null &&
                            item.revision !== topologyRevision &&
                            ` (${t("wqPinnedRevision")})`}
                        </span>
                      )}
                      <code className="text-muted-foreground">
                        {item.output_dir}
                      </code>
                      {item.child_task_id && (
                        <span className="font-mono text-muted-foreground">
                          {item.child_task_id}
                        </span>
                      )}
                      <button
                        type="button"
                        className="ml-auto rounded border px-1.5 py-0.5 text-[11px] hover:border-primary"
                        aria-expanded={isSelected}
                        aria-label={`${item.item_id} ${t(isSelected ? "wqCollapseItem" : "wqExpandItem")}`}
                        onClick={() =>
                          selectItem((prev) =>
                            prev === item.item_id ? "" : item.item_id,
                          )
                        }
                      >
                        {t(isSelected ? "wqCollapseItem" : "wqExpandItem")}
                      </button>
                    </div>
                    {item.wait_reason && (
                      <p className="text-muted-foreground">
                        {t("wqWaitReason")}:{" "}
                        {queueWaitReason(t, item.wait_reason)}
                      </p>
                    )}
                    {judgmentState?.status === "held" &&
                      judgmentState.holdEvent.reason &&
                      judgmentState.holdEvent.reason !== item.wait_reason && (
                        <p className="text-destructive">
                          {t("wqJudgmentHold")}:{" "}
                          {judgmentState.holdEvent.reason}
                        </p>
                      )}
                    {judgmentState?.status === "resumed" &&
                      judgmentState.resumedEvent.reason &&
                      judgmentState.resumedEvent.reason !==
                        item.wait_reason && (
                        <p className="text-muted-foreground">
                          {t("wqJudgmentResumed")}:{" "}
                          {judgmentState.resumedEvent.reason}
                        </p>
                      )}
                    {evidenceCheck?.reason && (
                      <p className="text-muted-foreground">
                        {t("wqEvidenceVerification")}: {evidenceCheck.reason}
                      </p>
                    )}
                    {item.summary && <p>{item.summary}</p>}
                    {item.error && (
                      <p className="text-destructive">{item.error}</p>
                    )}
                    {item.acp && (
                      <p className="text-muted-foreground">
                        {t("wqExchangeId")}: {item.acp.exchange_id} (
                        {item.acp.harness})
                        {item.acp.findings_ref &&
                          ` · ${t("wqFindingsRef")}: ${item.acp.findings_ref}`}
                        {item.acp.saved_files &&
                          item.acp.saved_files.length > 0 &&
                          ` · ${item.acp.saved_files.map((f) => f.path).join(", ")}`}
                      </p>
                    )}
                    {itemDeliveryLabels.length > 0 && (
                      <p className="text-muted-foreground">
                        {itemDeliveryLabels.join(" · ")}
                      </p>
                    )}
                    {item.follow_ups && item.follow_ups.length > 0 && (
                      <p className="text-muted-foreground">
                        {t("wqFollowUps")}: {item.follow_ups.length}
                      </p>
                    )}
                    {expandedItem && expandedItem.item_id === item.item_id && (
                      <WorkQueueItemDetails
                        item={expandedItem}
                        topologyRevision={topologyRevision}
                        evidenceGatesRetired={
                          queueSummary?.evidence_gates_retired
                        }
                      />
                    )}
                  </li>
                );
              })}
            </ul>
          )}
        </section>
      )}
      <MigrationHistorySection
        topologyRevision={topologyRevision}
        migrations={migrations}
        workPieces={workPieces}
        workQueues={workQueues}
        selectedPieceId={resolvedPieceId}
        onSelectPiece={selectPiece}
      />
      {!!doc.duties?.length && (
        <DutyList duties={doc.duties} held={heldDuties} changed={changed} />
      )}
      <ul aria-label={t("topLanes")} className="divide-y rounded border">
        {doc.participants.map((m) => (
          <li key={m.id} className="p-2 text-sm">
            <button
              className="font-medium underline"
              onClick={() => choose(m.id)}
            >
              {m.id}
            </button>{" "}
            · {t(memberKind(m))} · <Facts p={m} state={state.get(m.id)} />
            {laneHistory?.(m.id)}
          </li>
        ))}
      </ul>
    </div>
  );
}
export function TopologyFrame({
  snapshot,
  exchange,
  changed,
  laneHistory,
}: {
  snapshot: Snapshot;
  exchange: () => void;
  laneHistory?: (id: string) => ReactNode;
  changed?: string[];
}) {
  const { t } = useI18n();
  const c = snapshot.conductor;
  return (
    <>
      <button className="rounded border bg-surface p-2" onClick={exchange}>
        {t("topConductor")}
        {c && " · " + t(c.state)}
      </button>
      {c?.goal.goal && (
        <p>
          {t("taskGoal")} · {c.goal.goal}
        </p>
      )}
      {snapshot.migration_mode && (
        <div className="flex flex-wrap items-center gap-2">
          <MigrationModeBadge mode={snapshot.migration_mode} />
        </div>
      )}
      {snapshot.topology ? (
        <>
          <p className="text-xs text-muted-foreground">
            {t("wqRevision")}: {snapshot.topology.revision}
          </p>
          <TopologyPicture
            doc={snapshot.topology.document}
            topologyRevision={snapshot.topology.revision}
            states={snapshot.participants}
            workQueues={snapshot.work_queues}
            queueLimits={snapshot.queue_limits}
            threadIds={snapshot.thread_ids}
            migrations={snapshot.migrations}
            workPieces={snapshot.work_pieces}
            changed={changed}
            heldDuties={snapshot.duties}
            laneHistory={laneHistory}
          />
        </>
      ) : (
        <MigrationHistorySection
          migrations={snapshot.migrations}
          workPieces={snapshot.work_pieces}
          workQueues={snapshot.work_queues}
        />
      )}
    </>
  );
}
