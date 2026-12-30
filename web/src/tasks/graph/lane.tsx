import { Lock, Moon, Shield } from "lucide-react";
import { memo, type ReactNode } from "react";
import { EngineMark } from "../../agents/engine-mark";
import { formatBytes } from "../../format";
import { cn } from "../../lib/utils";
import { useCopy, useI18n } from "../../ui";
import { useTask } from "../context";
import { taskWords } from "../copy";
import type { Axis } from "./axis";
import type { Picked } from "./canvas";
import { graphCopy } from "./copy";
import { heights, LanePlot } from "./lane-plot";
import { workOf, type LaneRow } from "./lanes";
import { claimAt, presentAt, turnAt } from "./moment";
import type { Layer, RunNode, Story, StoryNode } from "./story";
import { addUsed, last, usedAt } from "./turns";
import { workOf as nameOfWork } from "./words";

/** Names, plots and counts stand below each other on every line. */
export const columns =
  "grid grid-cols-[132px_minmax(0,1fr)_60px_60px] gap-x-3 px-4 md:px-6";

/** One line: its name, what went on in it, and what it used so far. */
export function Lane({
  row,
  axis,
  story,
  at,
  until,
  shown,
  picked,
  pick,
}: {
  row: LaneRow;
  axis: Axis;
  story: Story;
  at: number;
  until: number;
  shown: ReadonlySet<Layer>;
  picked: Picked | null;
  pick: (picked: Picked) => void;
}) {
  const height = heights[row.kind];
  const nodes = nodesOf(row);
  const runs = nodes.filter((node): node is RunNode => node.kind === "run");
  // Only one of them works at a time where each has its own line.
  const busy =
    row.kind === "agent" ? undefined : runs.find((node) => turnAt(node, at));
  const turn = busy && last(workOf(busy), ({ from }) => from <= at);
  return (
    <div className={cn(columns, "items-center")}>
      <LaneName
        row={row}
        picked={
          !!picked && "id" in picked && nodes.some(({ id }) => id === picked.id)
        }
        pick={pick}
      />
      <div
        data-row={row.id}
        className="relative cursor-pointer border-t border-border/60"
        style={{ height }}
      >
        <LanePlot
          row={row}
          axis={axis}
          story={story}
          until={until}
          shown={shown}
        />
        {turn && (
          <span
            aria-hidden
            // How the call ended was not known at this moment.
            className="absolute bottom-[3px] h-[7px] bg-brand-mark ring-1 ring-background"
            style={{
              left: axis.x(turn.from),
              width: Math.max(2, axis.x(at) - axis.x(turn.from)),
            }}
          />
        )}
      </div>
      <LaneCells row={row} runs={runs} story={story} at={at} />
    </div>
  );
}

function nodesOf(row: LaneRow): StoryNode[] {
  switch (row.kind) {
    case "run":
    case "claim":
      return [row.node];
    case "agent":
    case "claims":
    case "judge":
      return row.nodes;
    case "presence":
    case "people":
      return [];
  }
}

const LaneName = memo(function LaneName({
  row,
  picked,
  pick,
}: {
  row: LaneRow;
  picked: boolean;
  pick: (picked: Picked) => void;
}) {
  const copy = useCopy(graphCopy);
  const task = useCopy(taskWords);
  const { runName, agentName, engineOf } = useTask();
  const mark = (id: string) => {
    const engine = engineOf(id);
    return (
      engine && (
        <EngineMark
          kind={engine.kind}
          provider={engine.provider}
          className="size-3 shrink-0"
        />
      )
    );
  };
  const button = (
    icon: ReactNode,
    name: string,
    target: string,
    aside?: string,
  ) => (
    <button
      type="button"
      aria-pressed={picked}
      onClick={() => pick({ id: target })}
      className="flex min-w-0 items-center gap-1.5 rounded-sm text-left text-[11px] text-muted-foreground transition-colors hover:text-foreground aria-pressed:font-medium aria-pressed:text-foreground [&_svg]:size-3 [&_svg]:shrink-0"
    >
      {icon}
      <span className="min-w-0 truncate">{name}</span>
      {aside && <span className="shrink-0 text-faint">{aside}</span>}
    </button>
  );
  switch (row.kind) {
    case "presence":
    case "people":
      return (
        <span className="truncate text-[11px] text-muted-foreground">
          {row.kind === "presence" ? copy.present : copy.people}
        </span>
      );
    case "run":
      return button(
        row.node.run.role_kind === "dreaming" ? (
          <Moon aria-hidden />
        ) : (
          mark(row.id)
        ),
        runName(row.id),
        row.id,
      );
    case "agent":
      return button(
        mark(row.nodes[0].id),
        agentName(row.agent),
        row.nodes[0].id,
        String(row.nodes.length),
      );
    case "claim":
      return button(<Lock aria-hidden />, nameOfWork(row.node.claim), row.id);
    case "claims":
      return button(
        <Lock aria-hidden />,
        copy.claims,
        row.nodes[0].id,
        String(row.nodes.length),
      );
    case "judge":
      return button(
        <Shield aria-hidden />,
        task.judge,
        row.nodes[row.nodes.length - 1].id,
      );
  }
});

function LaneCells({
  row,
  runs,
  story,
  at,
}: {
  row: LaneRow;
  runs: RunNode[];
  story: Story;
  at: number;
}) {
  const copy = useCopy(graphCopy);
  const { runName } = useTask();
  if (runs.length > 0) {
    const used = addUsed(runs.map(({ tally }) => usedAt(tally, at)));
    return <Counts tokens={used.input + used.output} bytes={used.bytes} />;
  }
  const says = (() => {
    switch (row.kind) {
      case "presence":
        return copy.presentOf(
          presentAt(story, at).present,
          story.task.max_concurrency,
        );
      case "claim": {
        if (row.node.born > at) return "";
        const { state, grant } = claimAt(row.node, at);
        return state === "held" ? runName(grant.holder) : copy.free;
      }
      case "claims": {
        const taken = row.nodes.filter(({ born }) => born <= at);
        const held = taken.filter((node) => claimAt(node, at).state === "held");
        return copy.held(held.length, taken.length);
      }
      default:
        return "";
    }
  })();
  return (
    <span className="col-span-2 truncate text-right text-[11px] text-muted-foreground tabular">
      {says}
    </span>
  );
}
const Counts = memo(function Counts({
  tokens,
  bytes,
}: {
  tokens: number;
  bytes: number;
}) {
  const { locale } = useI18n();
  const compact = new Intl.NumberFormat(locale, {
    notation: "compact",
    maximumFractionDigits: 1,
  });
  const cell =
    "truncate text-right font-mono text-[11px] text-muted-foreground";
  return (
    <>
      <span className={cell}>{tokens > 0 && compact.format(tokens)}</span>
      <span className={cell}>{bytes > 0 && formatBytes(bytes, locale)}</span>
    </>
  );
});
