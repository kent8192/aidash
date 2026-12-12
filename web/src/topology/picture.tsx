import type { ReactNode } from "react";
import { useState } from "react";
import { Layers } from "lucide-react";
import { useI18n } from "../ui";
import type {
  MemberState,
  QueueLimit,
  Snapshot,
  WorkQueueSummary,
} from "./api";
import {
  backFor,
  effectiveControl,
  memberKind,
  wakeName,
  type Member,
  type Topology,
} from "./document";
import { TopologyGraph } from "./graph";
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
  const hasHold =
    summary?.circuit_broken ||
    !!summary?.sign_in_hold ||
    !!summary?.outage_hold ||
    (summary?.waiting_outage ?? 0) > 0;
  return (
    <button
      type="button"
      onClick={onClick}
      aria-pressed={selected}
      className={
        "relative z-10 ml-1 inline-flex flex-wrap items-center gap-1 rounded border px-1.5 py-0.5 text-[11px] font-medium " +
        (selected
          ? "border-primary bg-primary/10 text-primary"
          : hasHold || (summary?.failed ?? 0) > 0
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
          <span>
            · {t("wqConcurrency")} {summary.current_concurrency}
            {summary.max_concurrency != null
              ? `/${summary.max_concurrency}`
              : ""}
          </span>
          {summary.circuit_broken && <span>· {t("wqCircuitBroken")}</span>}
          {summary.sign_in_hold && <span>· {t("wqSignInRequired")}</span>}
          {(summary.outage_hold || summary.waiting_outage > 0) && (
            <span>· {t("wqOutage")}</span>
          )}
        </>
      )}
    </button>
  );
}
type Props = {
  doc: Topology;
  states?: MemberState[];
  workQueues?: WorkQueueSummary[];
  queueLimits?: QueueLimit[];
  threadIds?: Record<string, string>;
  laneHistory?: (id: string) => ReactNode;
  changed?: string[];
};
export function TopologyPicture({
  doc,
  states = [],
  workQueues = [],
  queueLimits = [],
  threadIds = {},
  changed = [],
  laneHistory,
}: Props) {
  const { t } = useI18n();
  const [selected, select] = useState("");
  const [selectedLink, selectLink] = useState("");
  const [selectedQueue, selectQueue] = useState("");
  const state = new Map(states.map((p) => [p.id, p]));
  const queueMap = new Map(workQueues.map((q) => [q.queue, q]));
  const p = doc.participants.find((p) => p.id === selected);
  const detail = doc.threads.find((l) => l.id === selectedLink);
  const queueSummary = selectedQueue ? queueMap.get(selectedQueue) : undefined;
  const queueConfig = selectedQueue
    ? doc.load_balancing?.find((lb) => lb.queue === selectedQueue)
    : undefined;
  const queueLimit = selectedQueue
    ? queueLimits.find((limit) => limit.queue === selectedQueue)
    : undefined;
  const choose = (id: string) => {
    select(id);
    selectLink("");
    selectQueue("");
  };
  const link = (id: string) => {
    selectLink(id);
    select("");
    selectQueue("");
  };
  const chooseQueue = (queue: string) => {
    selectQueue((prev) => (prev === queue ? "" : queue));
    select("");
    selectLink("");
  };
  const threadList = (id: string) =>
    doc.threads.filter((l) => l.participants.includes(id));
  return (
    <div className="space-y-3">
      <TopologyGraph
        doc={doc}
        changed={changed}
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
            <small>
              {(["ask", "pass"] as const)
                .flatMap((k) =>
                  l[k].map((pair) => {
                    const back = k === "pass" ? backFor(l, pair) : undefined;
                    const direction =
                      t(k === "ask" ? "topAsk" : "topPass") +
                      " " +
                      pair.join(" → ");
                    if (!back) return direction;
                    const rounds =
                      back.rounds == null
                        ? t("topUnbounded")
                        : `×${back.rounds}`;
                    const control = t(
                      effectiveControl(back) === "fixed"
                        ? "topFixed"
                        : "topBreakContinue",
                    );
                    return `${direction} (${t("topBackPass")} · ${rounds} · ${control})`;
                  }),
                )
                .join(" · ")}
            </small>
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
      {selectedQueue && (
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
              onClick={() => selectQueue("")}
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
              {queueSummary.pending} · {t("wqFailed")} {queueSummary.failed} ·{" "}
              {t("wqConcurrency")} {queueSummary.current_concurrency}
              {queueSummary.max_concurrency != null
                ? `/${queueSummary.max_concurrency}`
                : ""}
            </p>
          )}
          {queueSummary?.circuit_broken && (
            <p className="text-xs text-destructive" role="alert">
              {t("wqCircuitBroken")}
            </p>
          )}
          {queueSummary?.sign_in_hold && (
            <p className="text-xs text-destructive" role="alert">
              {t("wqSignInRequired")} ·{" "}
              {queueSummary.sign_in_hold.profile.harness} (
              {queueSummary.sign_in_hold.request_id})
            </p>
          )}
          {queueSummary?.outage_hold && (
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
              {queueSummary.items.map((item) => (
                <li key={item.item_id} className="space-y-1 p-2 text-xs">
                  <div className="flex flex-wrap items-center gap-2">
                    <strong className="font-mono">{item.item_id}</strong>
                    <span>
                      {t("wqWave")}: {item.wave}
                    </span>
                    <span className="rounded border px-1 py-0.5">
                      {t("wqStatus_" + item.status)}
                    </span>
                    <code className="text-muted-foreground">
                      {item.output_dir}
                    </code>
                    {item.child_task_id && (
                      <span className="font-mono text-muted-foreground">
                        {item.child_task_id}
                      </span>
                    )}
                  </div>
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
                </li>
              ))}
            </ul>
          )}
        </section>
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
      {snapshot.topology && (
        <TopologyPicture
          doc={snapshot.topology.document}
          states={snapshot.participants}
          workQueues={snapshot.work_queues}
          queueLimits={snapshot.queue_limits}
          threadIds={snapshot.thread_ids}
          changed={changed}
          laneHistory={laneHistory}
        />
      )}
    </>
  );
}
