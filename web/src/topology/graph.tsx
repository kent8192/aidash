import { useRef, useState, type PointerEvent, type ReactNode } from "react";
import { Bot, Boxes, Terminal, UserRound } from "lucide-react";
import { useI18n } from "../ui";
import {
  backFor,
  effectiveControl,
  memberKind,
  type Topology,
} from "./document";
import { layout, threadLabelWidth, type Point } from "./layout";
import type { MigrationVisualLink } from "./migration";

const icons = {
  agent: Bot,
  external_agent: Terminal,
  node: Boxes,
  person: UserRound,
};
type Target = { kind: "participant" | "thread"; id: string };
type Drag = { source: Target; start: Point; end: Point; pointer: number };

function targetOf(element: Element | null): Target | undefined {
  const target = element?.closest<HTMLElement>(
    "[data-topology-target]",
  )?.dataset;
  const kind = target?.topologyTarget;
  if (target?.topologyId && (kind === "participant" || kind === "thread"))
    return { kind, id: target.topologyId };
}

export function TopologyGraph({
  doc,
  selectMember,
  selectThread,
  queueBadge,
  memberFacts,
  changed = [],
  migrationLinks = [],
  connect,
}: {
  doc: Topology;
  selectMember: (id: string) => void;
  selectThread: (id: string) => void;
  queueBadge: (id: string) => ReactNode;
  memberFacts?: (id: string) => ReactNode;
  changed?: string[];
  migrationLinks?: MigrationVisualLink[];
  connect?: (member: string, target: Target) => void;
}) {
  const { t } = useI18n();
  const drawn = layout(doc);
  const [preview, setPreview] = useState<Drag>();
  const drag = useRef<Drag | undefined>(undefined);
  const ignoreClick = useRef(false);
  const localPoint = (event: PointerEvent) => {
    const { left, top } = event.currentTarget.getBoundingClientRect();
    return { x: event.clientX - left, y: event.clientY - top };
  };

  return (
    <div
      className="max-w-full overflow-auto rounded-md border"
      aria-label={t("topDrawing")}
    >
      <div
        className="relative isolate"
        style={{ width: drawn.width, height: drawn.height }}
        onPointerDown={(event) => {
          if (!connect || !event.isPrimary || event.button !== 0) return;
          ignoreClick.current = false;
          const source = targetOf(event.target as Element);
          if (!source) return;
          const start = localPoint(event);
          drag.current = {
            source,
            start,
            end: start,
            pointer: event.pointerId,
          };
          (event.target as Element).setPointerCapture(event.pointerId);
        }}
        onPointerMove={(event) => {
          const current = drag.current;
          if (!current || event.pointerId !== current.pointer) return;
          const end = localPoint(event);
          if (
            Math.hypot(end.x - current.start.x, end.y - current.start.y) < 5 &&
            !ignoreClick.current
          )
            return;
          ignoreClick.current = true;
          setPreview({ ...current, end });
        }}
        onLostPointerCapture={(event) => {
          if (event.pointerId !== drag.current?.pointer) return;
          drag.current = undefined;
          setPreview(undefined);
        }}
        onPointerUp={(event) => {
          const current = drag.current;
          if (!current || event.pointerId !== current.pointer) return;
          drag.current = undefined;
          setPreview(undefined);
          if (!ignoreClick.current) return;
          const element = document.elementFromPoint(
            event.clientX,
            event.clientY,
          );
          const target = event.currentTarget.contains(element)
            ? targetOf(element)
            : undefined;
          if (!target) return;
          if (current.source.kind === "participant")
            connect?.(current.source.id, target);
          else if (target.kind === "participant")
            connect?.(target.id, current.source);
        }}
        onClickCapture={(event) => {
          if (ignoreClick.current && event.detail > 0) {
            ignoreClick.current = false;
            event.stopPropagation();
          }
        }}
      >
        {drawn.frames.map((frame) => (
          <div
            key={frame.queue}
            style={{
              left: frame.x,
              top: frame.y,
              width: frame.width,
              height: frame.height,
            }}
            className={
              "absolute rounded-md border p-2 " +
              (changed.includes("queue/" + frame.queue)
                ? "border-primary bg-accent"
                : "border-border bg-muted/20")
            }
          >
            {queueBadge(frame.queue)}
          </div>
        ))}
        <svg
          className="pointer-events-none absolute inset-0"
          width={drawn.width}
          height={drawn.height}
          aria-hidden="true"
        >
          {drawn.edges.map(({ thread, segments, point, label }) => (
            <g
              key={thread.id}
              data-topology-thread={thread.id}
              className={
                changed.includes("thread/" + thread.id)
                  ? "text-primary"
                  : "text-muted-foreground"
              }
              stroke="currentColor"
              fill="none"
            >
              {point && (
                <circle cx={label.x} cy={label.y} r="5" fill="currentColor" />
              )}
              {segments.map(({ from, to, path, marksAt }) => {
                const marks = (["ask", "pass"] as const).flatMap((kind) =>
                  (["forward", "reverse", "loop"] as const).flatMap(
                    (direction) => {
                      const matches = thread[kind].filter(([a, b]) => {
                        if (from === to)
                          return (
                            direction === "forward" && a === from && b === to
                          );
                        if (a === b)
                          return (
                            direction === "loop" && (a === from || a === to)
                          );
                        if (direction === "forward")
                          return a === from && (to === undefined || b === to);
                        if (direction === "reverse")
                          return b === from && (to === undefined || a === to);
                        return false;
                      });
                      return matches.length
                        ? [{ kind, direction, matches }]
                        : [];
                    },
                  ),
                );
                return (
                  <g key={from}>
                    <path
                      d={path}
                      strokeWidth={
                        changed.includes("thread/" + thread.id) ? 2 : 1
                      }
                    />
                    {marks.map(({ kind, direction, matches }, index) => {
                      const { x, y, angle } = marksAt(
                        0.28 + (0.44 * (index + 1)) / (marks.length + 1),
                      );
                      const backs =
                        kind === "pass"
                          ? matches.flatMap(
                              (pair) => backFor(thread, pair) ?? [],
                            )
                          : [];
                      return (
                        <g
                          key={kind + direction}
                          transform={`translate(${x} ${y})`}
                        >
                          <path
                            d={
                              direction === "loop"
                                ? "M3,1 A4,4 0 1 0 0,4 M-1,1 L0,4 L3,4"
                                : "M-5,-4 L0,0 L-5,4 M-9,0 H0"
                            }
                            transform={
                              direction === "loop"
                                ? undefined
                                : `rotate(${angle + (direction === "reverse" ? 180 : 0)})`
                            }
                            className={
                              kind === "ask"
                                ? "stroke-primary"
                                : "stroke-foreground"
                            }
                            strokeDasharray={kind === "ask" ? "2 1" : undefined}
                            strokeWidth="1.5"
                          />
                          {!!backs.length && (
                            <text
                              x="8"
                              y="-8"
                              className="fill-foreground text-[10px] [paint-order:stroke] stroke-surface"
                              strokeWidth="3"
                            >
                              ↶
                              {[
                                ...new Set(
                                  backs.map(
                                    (back) =>
                                      `${back.rounds ?? "∞"}${effectiveControl(back) === "break_continue" ? " ⎋" : ""}`,
                                  ),
                                ),
                              ].join("/")}
                            </text>
                          )}
                          <title>
                            {matches
                              .map(
                                ([a, b]) =>
                                  `${t(kind === "ask" ? "topAsk" : "topPass")} ${a} → ${b}`,
                              )
                              .join(" · ")}
                          </title>
                        </g>
                      );
                    })}
                  </g>
                );
              })}
            </g>
          ))}
          {migrationLinks.map((link, index) => {
            const from = drawn.positions.get(link.fromHolder);
            const to = drawn.positions.get(link.toHolder);
            if (!from || !to) return null;
            const dx = to.x - from.x;
            const dy = to.y - from.y;
            const dist = Math.hypot(dx, dy) || 1;
            const nx = (-dy / dist) * 26;
            const ny = (dx / dist) * 26;
            const cx = (from.x + to.x) / 2 + nx;
            const cy = (from.y + to.y) / 2 + ny;
            const path =
              link.fromHolder === link.toHolder
                ? `M${from.x - 12},${from.y - 24} C${from.x - 32},${from.y - 52} ${from.x + 32},${from.y - 52} ${from.x + 12},${from.y - 24}`
                : `M${from.x},${from.y} Q${cx},${cy} ${to.x},${to.y}`;
            const angle =
              link.fromHolder === link.toHolder
                ? 60
                : (Math.atan2(to.y - cy, to.x - cx) * 180) / Math.PI;
            const midX =
              link.fromHolder === link.toHolder
                ? from.x
                : 0.25 * from.x + 0.5 * cx + 0.25 * to.x;
            const midY =
              link.fromHolder === link.toHolder
                ? from.y - 44
                : 0.25 * from.y + 0.5 * cy + 0.25 * to.y;
            return (
              <g
                key={`${link.migrationId}-${link.fromHolder}-${link.toHolder}-${index}`}
                data-migration-link={`${link.fromHolder}->${link.toHolder}`}
                className={
                  link.active ? "text-primary" : "text-muted-foreground"
                }
                stroke="currentColor"
                fill="none"
              >
                <path
                  d={path}
                  strokeWidth={link.active ? 2 : 1.5}
                  strokeDasharray="4 3"
                />
                <path
                  d="M-5,-4 L0,0 L-5,4"
                  transform={`translate(${midX} ${midY}) rotate(${angle})`}
                  strokeWidth="1.5"
                />
                <title>
                  {link.kind}: {link.label}
                </title>
              </g>
            );
          })}
          {preview && (
            <line
              x1={preview.start.x}
              y1={preview.start.y}
              x2={preview.end.x}
              y2={preview.end.y}
              className="stroke-primary"
              strokeWidth="2"
              strokeDasharray="5 3"
            />
          )}
        </svg>
        {drawn.edges.map(({ thread, point, label }) => (
          <button
            key={thread.id}
            type="button"
            data-topology-target="thread"
            data-topology-id={thread.id}
            className={
              "absolute flex -translate-x-1/2 -translate-y-1/2 items-center gap-1 whitespace-nowrap rounded border bg-surface px-1 text-[11px] " +
              (changed.includes("thread/" + thread.id)
                ? "border-primary text-primary "
                : "border-border ") +
              (connect
                ? "touch-none select-none after:absolute after:inset-x-0 after:top-full after:h-4 "
                : "")
            }
            style={{
              left: label.x,
              top: label.y - (point ? 14 : 17),
              maxWidth: threadLabelWidth,
            }}
            title={thread.why}
            onClick={() => selectThread(thread.id)}
          >
            <span className="truncate">{thread.id}</span>
          </button>
        ))}
        {doc.participants.map((member) => {
          const pos = drawn.positions.get(member.id);
          if (!pos) return null;
          const Icon = icons[memberKind(member)];
          return (
            <button
              type="button"
              key={member.id}
              data-topology-target="participant"
              data-topology-id={member.id}
              className={
                "absolute grid w-32 -translate-x-1/2 -translate-y-1/2 justify-items-center rounded border bg-surface p-1 text-xs " +
                (changed.includes("participant/" + member.id)
                  ? "border-primary ring-2 ring-primary "
                  : "border-border ") +
                (connect ? "touch-none select-none " : "")
              }
              style={{ left: pos.x, top: pos.y }}
              onClick={() => selectMember(member.id)}
            >
              <span className="flex items-center gap-1">
                <Icon size={14} />
                {member.id}
              </span>
              <small>
                {[
                  doc.entry_points.includes(member.id) && t("topEntry"),
                  doc.exit_points.includes(member.id) && t("topExit"),
                ]
                  .filter(Boolean)
                  .join(" · ")}
              </small>
              {memberFacts?.(member.id)}
            </button>
          );
        })}
      </div>
    </div>
  );
}
