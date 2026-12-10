import type { ReactNode } from "react";
import { useId, useState } from "react";
import { Bot, Boxes, Layers, Terminal, UserRound } from "lucide-react";
import { useI18n } from "../ui";
import type {
  MemberState,
  QueueLimit,
  Snapshot,
  WorkQueueSummary,
} from "./api";
import { memberKind, wakeName, type Member, type Topology } from "./document";
import { layout, roundLabels, type Point } from "./layout";
const icons = {
  agent: Bot,
  external_agent: Terminal,
  node: Boxes,
  person: UserRound,
};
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
  const marker = useId().replace(/:/g, "");
  const [selected, select] = useState("");
  const [selectedLink, selectLink] = useState("");
  const [selectedQueue, selectQueue] = useState("");
  const drawn = layout(doc);
  const roundsFor = roundLabels(doc);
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
      <div
        className="max-w-full overflow-auto rounded-md border"
        aria-label={t("topDrawing")}
      >
        <div
          className="relative isolate"
          style={{ width: drawn.width, height: drawn.height }}
        >
          {drawn.regions.map((r) => (
            <div
              key={r.path}
              style={{ left: r.x, top: r.y, width: r.width, height: r.height }}
              className={
                "absolute rounded-md border p-2 text-xs " +
                (changed.includes("shape")
                  ? "border-primary bg-accent"
                  : "border-border bg-muted/20")
              }
            >
              <div className="flex flex-wrap items-center gap-1">
                <strong>
                  {r.shape.name}
                  {r.shape.copies ? " ×" + r.shape.copies : ""}
                </strong>
                <span>· {r.shape.why}</span>
                {r.shape.queue && (
                  <WorkQueueBadge
                    queue={r.shape.queue}
                    summary={queueMap.get(r.shape.queue)}
                    selected={selectedQueue === r.shape.queue}
                    onClick={() => chooseQueue(r.shape.queue!)}
                  />
                )}
              </div>
            </div>
          ))}
          <svg
            className="pointer-events-none absolute inset-0"
            width={drawn.width}
            height={drawn.height}
            aria-hidden="true"
          >
            <defs>
              <marker
                id={marker}
                viewBox="0 0 10 10"
                refX="9"
                refY="5"
                markerWidth="6"
                markerHeight="6"
                orient="auto-start-reverse"
              >
                <path d="M0 0 L10 5 L0 10z" fill="currentColor" />
              </marker>
            </defs>
            {doc.threads.map((l, i) => {
              if (l.participants.every((id) => !drawn.positions.has(id)))
                return null;
              const points = l.participants
                .map((id) => drawn.positionFor(id))
                .filter((v): v is Point => !!v);
              if (!points.length) return null;
              const center = {
                x: points.reduce((sum, p) => sum + p.x, 0) / points.length,
                y:
                  points.reduce((sum, p) => sum + p.y, 0) / points.length -
                  32 -
                  (i % 3) * 12,
              };
              return (
                <g
                  key={l.id}
                  className={
                    changed.includes(l.id)
                      ? "text-primary"
                      : "text-muted-foreground"
                  }
                  stroke="currentColor"
                  fill="none"
                >
                  {points.map((p, i) => (
                    <path
                      key={i}
                      d={`M${p.x},${p.y} L${center.x},${center.y}`}
                    />
                  ))}
                  {(["ask", "pass"] as const).flatMap((kind, k) =>
                    l[kind].map(([a, b], j) => {
                      const start = drawn.positionFor(a),
                        end = drawn.positionFor(b);
                      if (!start || !end) return null;
                      const dx = end.x - start.x,
                        dy = end.y - start.y,
                        len = Math.hypot(dx, dy) || 1;
                      const inset = Math.min(
                        0.45,
                        1 / Math.max(Math.abs(dx) / 68, Math.abs(dy) / 32),
                      );
                      const cx =
                          (start.x + end.x) / 2 +
                          (dy / len) * (k === 0 ? 32 : 56),
                        cy =
                          (start.y + end.y) / 2 -
                          (dx / len) * (k === 0 ? 32 : 56);
                      const labelX = (start.x + end.x + 2 * cx) / 4,
                        labelY = (start.y + end.y + 2 * cy) / 4;
                      const rounds =
                        kind === "pass" ? roundsFor(a, b) : undefined;
                      return (
                        <g key={kind + j}>
                          <path
                            d={
                              a === b
                                ? `M${start.x - 48},${start.y - 12} c-65,-64 65,-64 100,-8`
                                : `M${start.x},${start.y} Q${cx},${cy} ${end.x - dx * inset},${end.y - dy * inset}`
                            }
                            strokeDasharray={k ? undefined : "4 3"}
                            markerEnd={`url(#${marker})`}
                          >
                            <title>
                              {kind} {a} → {b}
                            </title>
                          </path>
                          <text
                            x={a === b ? start.x : labelX}
                            y={a === b ? start.y - 54 : labelY}
                            textAnchor="middle"
                            className="fill-foreground text-[10px]"
                            stroke="none"
                          >
                            {kind}
                            {rounds ? " ×" + rounds : ""}
                          </text>
                        </g>
                      );
                    }),
                  )}
                  <a
                    href={
                      threadIds[l.id] ? threadUrl(threadIds[l.id]) : undefined
                    }
                    onClick={() => link(l.id)}
                    className="pointer-events-auto cursor-pointer"
                  >
                    <title>
                      {l.id} · {l.why}
                    </title>
                    {points.map((p, i) => (
                      <path
                        key={i}
                        d={`M${p.x},${p.y} L${center.x},${center.y}`}
                        stroke="transparent"
                        strokeWidth="12"
                      />
                    ))}
                    {l.wake && (
                      <circle
                        cx={center.x}
                        cy={center.y}
                        r="7"
                        fill="currentColor"
                      />
                    )}
                    <text
                      x={center.x}
                      y={center.y - 5}
                      textAnchor="middle"
                      className="fill-foreground text-[11px]"
                      stroke="none"
                    >
                      {l.id}
                      {l.wake && " · " + wakeName(l.wake)}
                    </text>
                  </a>
                </g>
              );
            })}
          </svg>
          {doc.participants.map((m) => {
            const pos = drawn.positions.get(m.id);
            if (!pos) return null;
            const Icon = icons[memberKind(m)],
              live = state.get(m.id);
            return (
              <button
                type="button"
                key={m.id}
                onClick={() => choose(m.id)}
                className={
                  "absolute grid w-32 -translate-x-1/2 -translate-y-1/2 justify-items-center rounded border bg-surface p-1 text-xs " +
                  (changed.includes(m.id)
                    ? "border-primary ring-2 ring-primary"
                    : "border-border")
                }
                style={{ left: pos.x, top: pos.y }}
              >
                <span className="flex items-center gap-1">
                  <Icon size={14} />
                  {m.id}
                </span>
                <small>
                  {[
                    doc.entry_points.includes(m.id) && t("topEntry"),
                    doc.exit_points.includes(m.id) && t("topExit"),
                    live && t(live.state),
                  ]
                    .filter(Boolean)
                    .join(" · ")}
                </small>
                {live?.current_work && !("node" in m) && (
                  <span>{live.current_work.title}</span>
                )}
                {!!live?.open_questions && !("node" in m) && (
                  <span>
                    {t("kanbanQuestions")} {live.open_questions}
                  </span>
                )}
              </button>
            );
          })}
        </div>
      </div>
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
          <li key={l.id}>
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
                  l[k].map(([a, b]) => {
                    const n = k === "pass" ? roundsFor(a, b) : undefined;
                    return `${k} ${a} → ${b}` + (n ? ` ×${n}` : "");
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
