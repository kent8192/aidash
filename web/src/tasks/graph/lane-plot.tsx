import { area, curveStepAfter, max } from "d3";
import { memo, type ReactNode } from "react";
import type { Judgment } from "../../api/types";
import { cn } from "../../lib/utils";
import type { Axis } from "./axis";
import {
  barsOf,
  densityOf,
  ticksOf,
  toolSpansOf,
  workOf,
  type LaneRow,
} from "./lanes";
import type { Badge } from "./look";
import { badges } from "./marks";
import type { Layer, RunNode, Story } from "./story";

export const heights: Record<LaneRow["kind"], number> = {
  presence: 34,
  people: 20,
  runs: 30,
  agent: 26,
  run: 20,
  claims: 30,
  claim: 18,
  judge: 22,
};

const plotOf = (
  row: LaneRow,
  axis: Axis,
  story: Story,
  until: number,
  shown: ReadonlySet<Layer>,
): ReactNode => {
  const height = heights[row.kind];
  switch (row.kind) {
    case "presence":
      return <RunCounts runs={story.runs} {...{ axis, until, height }} />;
    case "runs":
    case "agent":
      return <RunCounts runs={row.nodes} {...{ axis, until, height }} />;
    case "people":
      return (
        <>
          <path
            d={barsOf(
              row.asks.map(({ born, settled }) => ({
                from: born,
                until: settled,
              })),
              axis,
              until,
              { y: height - 10, height: 7 },
            )}
            className="fill-warning/60"
          />
          <Ticks events={row.events} {...{ axis, shown }} />
        </>
      );
    case "run":
      return (
        <>
          <RunBars runs={[row.node]} {...{ axis, until, height }} />
          <Ticks events={row.events} {...{ axis, shown }} />
        </>
      );
    case "claim":
      return (
        <>
          <path
            d={barsOf(row.node.grants, axis, until, { y: 5, height: 9 })}
            className="fill-graph-claim/70"
          />
          {/* Where the work went to the next one. */}
          <path
            d={row.node.grants
              .slice(1)
              .map(({ from }) => `M${axis.x(from)} 4v11`)
              .join("")}
            strokeWidth={2}
            className="stroke-background"
          />
        </>
      );
    case "claims": {
      const levels = densityOf(
        row.nodes.flatMap(({ grants }) => grants),
        axis,
        until,
      );
      return (
        <path
          d={outline(levels, max(levels) || 1, height)}
          className="fill-graph-claim/60"
        />
      );
    }
    case "judge":
      return (
        <>
          <RunBars runs={row.nodes} {...{ axis, until, height }} />
          <Judgments judgments={row.judgments} {...{ axis, until, height }} />
        </>
      );
  }
};

/** How many Runs took part, how many of them worked, and with tools. */
const RunCounts = ({
  runs,
  axis,
  until,
  height,
}: PlotProps & { runs: RunNode[] }) => {
  const present = densityOf(
    runs.map(({ born, ended }) => ({ from: born, until: ended })),
    axis,
    until,
  );
  const most = max(present) || 1;
  return (
    <>
      <path
        d={outline(present, most, height)}
        className="fill-neutral-soft stroke-edge"
      />
      <path
        d={outline(densityOf(runs.flatMap(workOf), axis, until), most, height)}
        className="fill-brand-mark/55"
      />
      <path
        d={outline(
          densityOf(runs.flatMap(toolSpansOf), axis, until),
          most,
          height,
        )}
        className="fill-(--graph-tool)"
      />
    </>
  );
};

/**
 * One line for a Run: when it took part, worked, used a tool, waited or was
 * refused.
 */
const RunBars = ({
  runs,
  axis,
  until,
  height,
}: PlotProps & { runs: RunNode[] }) => {
  const bars = (
    spans: { from: number; until: number | null }[],
    y: number,
    size: number,
    least?: number,
  ) => barsOf(spans, axis, until, { y: height - y, height: size, least });
  return (
    <>
      <path
        d={bars(
          runs.map(({ born, ended }) => ({ from: born, until: ended })),
          7,
          1,
        )}
        className="fill-border-strong"
      />
      {/* Where a Run left; the line of one that is still there goes on. */}
      <path
        d={runs
          .map(({ ended }) =>
            ended === null ? "" : `M${axis.x(ended)} ${height - 11}v8`,
          )
          .join("")}
        strokeWidth={1.5}
        className="stroke-border-strong"
      />
      <path
        d={bars(runs.flatMap(workOf), 10, 7)}
        className="fill-brand-mark/50"
      />
      <path
        // Most tools take no time that could be seen.
        d={bars(runs.flatMap(toolSpansOf), 3 + TOOL_BAR, TOOL_BAR, 3)}
        className="tool-bar fill-(--graph-tool)"
      />
      <path
        d={bars(
          runs.flatMap(({ turns }) => turns.filter(({ refused }) => refused)),
          11,
          9,
        )}
        className="fill-destructive"
      />
      <path
        d={bars(
          runs.flatMap(({ waits }) => waits).sort((a, b) => a.from - b.from),
          8,
          3,
        )}
        className="fill-warning"
      />
    </>
  );
};

const Ticks = ({
  events,
  axis,
  shown,
}: {
  events: Story["events"];
  axis: Axis;
  shown: ReadonlySet<Layer>;
}) => {
  return [
    ...ticksOf(
      events.filter(({ layer }) => shown.has(layer)),
      axis,
      5,
    ),
  ].map(([layer, path]) => (
    <path key={layer} d={path} className={`layer-${layer} fill-(--layer)`} />
  ));
};

/** When each judgment went on, and how it ended. */
const Judgments = ({
  judgments,
  axis,
  until,
  height,
}: PlotProps & { judgments: Judgment[] }) => {
  let last = -Infinity;
  return [...judgments]
    .sort((left, right) => left.number - right.number)
    .map(({ id, started_at, settled_at, verdict }) => {
      const from = Date.parse(started_at);
      const end = settled_at === null ? null : Date.parse(settled_at);
      const look =
        verdictLooks[end === null ? "none" : (verdict?.verdict ?? "none")];
      const x = axis.x(end ?? until);
      const room = x - last >= 14;
      if (room) last = x;
      return (
        <g key={id}>
          <path
            d={barsOf([{ from, until: end }], axis, until, {
              y: 3,
              height: height - 14,
            })}
            className={look.bar}
          />
          {look.badge && room && (
            <g transform={`translate(${x},7)`}>
              <rect
                x={-6}
                y={-6}
                width={12}
                height={12}
                rx={3}
                strokeWidth={1.5}
                className={cn(look.sign, "stroke-background")}
              />
              <path
                d={badges[look.badge]}
                transform="scale(0.85)"
                strokeWidth={2}
                strokeLinecap="round"
                className="fill-none stroke-background"
              />
            </g>
          )}
        </g>
      );
    });
};

/** Everything on a line that does not depend on the moment that is shown. */
export const LanePlot = memo(
  ({
    row,
    axis,
    story,
    until,
    shown,
  }: {
    row: LaneRow;
    axis: Axis;
    story: Story;
    until: number;
    shown: ReadonlySet<Layer>;
  }) => {
    const height = heights[row.kind];
    if (axis.width === 0) return null;
    return (
      <svg
        aria-hidden
        width={axis.width}
        height={height}
        className="absolute inset-0 overflow-visible"
      >
        {plotOf(row, axis, story, until, shown)}
      </svg>
    );
  },
);

type PlotProps = { axis: Axis; until: number; height: number };

const outline = (levels: number[], most: number, height: number) =>
  area<number>()
    .x((_, index) => index)
    .y0(height - 1)
    .y1((level) => height - 1 - (level / most) * (height - 5))
    .curve(curveStepAfter)(levels) ?? undefined;

/** How a tool shows on the line of its Run: lower than the turn around it. */
export const TOOL_BAR = 5;

const verdictLooks: Record<
  "accepted" | "defect_reported" | "needs_human_decision" | "none",
  { badge: Badge | null; bar: string; sign: string }
> = {
  accepted: {
    badge: "check",
    bar: "fill-success/45",
    sign: "fill-success",
  },
  defect_reported: {
    badge: "cross",
    bar: "fill-destructive/45",
    sign: "fill-destructive",
  },
  needs_human_decision: {
    badge: "question",
    bar: "fill-warning/45",
    sign: "fill-warning",
  },
  none: { badge: null, bar: "fill-graph-judgment/45", sign: "" },
};
