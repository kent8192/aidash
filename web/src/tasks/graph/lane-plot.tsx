import { area, curveStepAfter, max } from "d3";
import { memo, type ReactNode } from "react";
import type { Judgment } from "../../api/types";
import { cn } from "../../lib/utils";
import type { Axis } from "./axis";
import { barsOf, densityOf, ticksOf, workOf, type LaneRow } from "./lanes";
import type { Badge } from "./look";
import { badges } from "./marks";
import type { Layer, RunNode, Story } from "./story";

export const heights: Record<LaneRow["kind"], number> = {
  presence: 34,
  people: 20,
  run: 20,
  agent: 30,
  claim: 18,
  claims: 26,
  judge: 22,
};

/** Everything on a line that does not depend on the moment that is shown. */
export const LanePlot = memo(function LanePlot({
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
}) {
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
});

function plotOf(
  row: LaneRow,
  axis: Axis,
  story: Story,
  until: number,
  shown: ReadonlySet<Layer>,
): ReactNode {
  const height = heights[row.kind];
  switch (row.kind) {
    case "presence":
      return <RunCounts runs={story.runs} {...{ axis, until, height }} />;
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
}

type PlotProps = { axis: Axis; until: number; height: number };

const outline = (levels: number[], most: number, height: number) =>
  area<number>()
    .x((_, index) => index)
    .y0(height - 1)
    .y1((level) => height - 1 - (level / most) * (height - 5))
    .curve(curveStepAfter)(levels) ?? undefined;

/** How many Runs took part, and in how many of them the model worked. */
function RunCounts({
  runs,
  axis,
  until,
  height,
}: PlotProps & { runs: RunNode[] }) {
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
    </>
  );
}

/** One line for a Run: when it took part, worked, waited or was refused. */
function RunBars({
  runs,
  axis,
  until,
  height,
}: PlotProps & { runs: RunNode[] }) {
  const bars = (
    spans: { from: number; until: number | null }[],
    y: number,
    size: number,
  ) => barsOf(spans, axis, until, { y: height - y, height: size });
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
      <path
        d={bars(
          runs.flatMap(({ waits }) => waits),
          8,
          3,
        )}
        className="fill-warning"
      />
      <path
        d={bars(runs.flatMap(workOf), 10, 7)}
        className="fill-brand-mark/50"
      />
      <path
        d={bars(
          runs.flatMap(({ turns }) => turns.filter(({ refused }) => refused)),
          11,
          9,
        )}
        className="fill-destructive"
      />
    </>
  );
}

function Ticks({
  events,
  axis,
  shown,
}: {
  events: Story["events"];
  axis: Axis;
  shown: ReadonlySet<Layer>;
}) {
  return [
    ...ticksOf(
      events.filter(({ layer }) => shown.has(layer)),
      axis,
      5,
    ),
  ].map(([layer, path]) => (
    <path key={layer} d={path} className={`layer-${layer} fill-(--layer)`} />
  ));
}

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
/** When each judgment went on, and how it ended. */
function Judgments({
  judgments,
  axis,
  until,
  height,
}: PlotProps & { judgments: Judgment[] }) {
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
              <circle
                r={6}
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
}
