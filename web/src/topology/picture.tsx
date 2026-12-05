import type { ReactNode } from "react";
import { useId, useState } from "react";
import { Bot, Boxes, NotebookPen, UserRound } from "lucide-react";
import { useI18n } from "../ui";
import type { MemberState, Snapshot } from "./api";
import { memberKind, wakeName, type Member, type Topology } from "./document";
import { layout, roundLabels, type Point } from "./layout";
const icons = {
  agent: Bot,
  draft: NotebookPen,
  node: Boxes,
  person: UserRound,
};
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
type Props = {
  doc: Topology;
  states?: MemberState[];
  threadIds?: Record<string, string>;
  laneHistory?: (id: string) => ReactNode;
  changed?: string[];
};
export function TopologyPicture({
  doc,
  states = [],
  threadIds = {},
  changed = [],
  laneHistory,
}: Props) {
  const { t } = useI18n();
  const marker = useId().replace(/:/g, "");
  const [selected, select] = useState("");
  const [selectedLink, selectLink] = useState("");
  const drawn = layout(doc);
  const roundsFor = roundLabels(doc);
  const state = new Map(states.map((p) => [p.id, p]));
  const p = doc.participants.find((p) => p.id === selected);
  const detail = doc.threads.find((l) => l.id === selectedLink);
  const choose = (id: string) => {
    select(id);
    selectLink("");
  };
  const link = (id: string) => {
    selectLink(id);
    select("");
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
              <strong>
                {r.shape.name}
                {r.shape.copies ? " ×" + r.shape.copies : ""}
              </strong>{" "}
              · {r.shape.why}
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
          {!("node" in p) && (
            <>
              <p>{p.role}</p>
              <p>
                {t("model")} · {p.model ?? "—"}
              </p>
              <p>
                {t("tools")} · {p.tools?.join(", ") || "—"}
              </p>
              <p>{p.why}</p>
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
            </>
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
          threadIds={snapshot.thread_ids}
          changed={changed}
          laneHistory={laneHistory}
        />
      )}
    </>
  );
}
