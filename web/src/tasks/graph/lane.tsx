import {
  ChevronRight,
  Lock,
  Moon,
  Shield,
  Target,
  UsersRound,
} from "lucide-react";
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
import { heights, LanePlot, TOOL_BAR } from "./lane-plot";
import { toolSpansOf, workOf, type LaneRow } from "./lanes";
import { claimAt, heldAt, joinedBy, presentAt, runAt, turnAt } from "./moment";
import type { Layer, RunNode, Story, StoryNode } from "./story";
import { addUsed, last, usedAt } from "./turns";
import { workOf as nameOfWork } from "./words";

/** Names, plots and counts stand below each other on every line. */
export const columns =
  "grid grid-cols-[var(--lane-names)_minmax(0,1fr)_60px_60px] gap-x-3 px-4 md:px-6";

/** One line: its name, what went on in it, and what it used so far. */
export const Lane = ({
  row,
  axis,
  story,
  at,
  until,
  shown,
  picked,
  pick,
  fold,
}: {
  row: LaneRow;
  axis: Axis;
  story: Story;
  at: number;
  until: number;
  shown: ReadonlySet<Layer>;
  picked: Picked | null;
  pick: (picked: Picked) => void;
  fold: Fold;
}) => {
  const copy = useCopy(graphCopy);
  const height = heights[row.kind];
  const nodes = nodesOf(row);
  const runs = nodes.filter((node): node is RunNode => node.kind === "run");
  // Only one of them works at a time where each has its own line.
  const own = "open" in row ? [] : runs;
  const thinking = own.find(
    (node) => turnAt(node, at) && runAt(node, at).state !== "waiting",
  );
  const acting = own.find((node) => runAt(node, at).state === "acting");
  const started = ({ from }: { from: number }) => from <= at;
  const turn = thinking && last(workOf(thinking), started);
  const tool = acting && last(toolSpansOf(acting), started);
  const soFar = ({ from }: { from: number }) => ({
    left: axis.x(from),
    width: Math.max(2, axis.x(at) - axis.x(from)),
  });
  const total = (() => {
    if (row.kind === "runs")
      return copy.agentsGroup(
        presentAt({ runs: row.nodes }, at).present,
        joinedBy(row.nodes, at).length,
      );
    return row.kind === "claims"
      ? copy.claimsGroup(heldAt(row.nodes, at).length)
      : "";
  })();
  return (
    <div className={cn(columns, "items-center")}>
      <LaneName
        row={row}
        picked={
          !!picked && "id" in picked && nodes.some(({ id }) => id === picked.id)
        }
        total={total}
        presence={row.kind === "run" ? presenceOf(row.node, at) : null}
        pick={pick}
        fold={fold}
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
            style={soFar(turn)}
          />
        )}
        {tool && (
          <span
            aria-hidden
            className="absolute bottom-[3px] bg-(--graph-tool) motion-safe:animate-pulse"
            style={{ ...soFar(tool), height: TOOL_BAR }}
          />
        )}
      </div>
      <LaneCells row={row} runs={runs} story={story} at={at} />
    </div>
  );
};

const nodesOf = (row: LaneRow): StoryNode[] => {
  switch (row.kind) {
    case "run":
    case "claim":
      return [row.node];
    case "runs":
    case "agent":
    case "claims":
    case "judge":
      return row.nodes;
    case "presence":
    case "people":
      return [];
  }
};

/** Whether a Run takes part at a moment; `null` before it joined. */
const presenceOf = (
  { born, ended }: RunNode,
  at: number,
): "present" | "ended" | null => {
  if (ended !== null && at >= ended) return "ended";
  return born <= at ? "present" : null;
};

type Fold = (id: string, open: boolean) => void;
/** What the names of the lanes become while there is only room for icons. */
const wordy = "group-data-narrow/tracks:sr-only";

const label =
  "flex min-w-0 items-center gap-1.5 rounded-sm text-left text-[11px] text-muted-foreground transition-colors hover:text-foreground aria-pressed:font-medium aria-pressed:text-foreground [&_svg]:size-3 [&_svg]:shrink-0";

const LaneName = memo(
  ({
    row,
    picked,
    total,
    presence,
    pick,
    fold,
  }: {
    row: LaneRow;
    picked: boolean;
    /** What a group is called, with how many of it are active. */
    total: string;
    /** Of the Run that a line is about. */
    presence: ReturnType<typeof presenceOf>;
    pick: (picked: Picked) => void;
    fold: Fold;
  }) => {
    const copy = useCopy(graphCopy);
    const task = useCopy(taskWords);
    const { runName, agentName, engineOf } = useTask();
    const mark = (id: string) => {
      const engine = engineOf(id);
      return (
        engine && <EngineMark kind={engine.kind} className="size-3 shrink-0" />
      );
    };
    const button = (
      icon: ReactNode,
      name: string,
      target: string,
      inside = false,
    ) => (
      <button
        type="button"
        aria-pressed={picked}
        title={name}
        onClick={() => pick({ id: target })}
        className={cn(
          label,
          inside && "pl-[18px] group-data-narrow/tracks:pl-0",
          presence === "present" && "text-foreground",
          presence === "ended" && "opacity-55",
        )}
      >
        {icon}
        <span className={cn("min-w-0 truncate", wordy)}>{name}</span>
        {presence === "present" && (
          <span
            aria-hidden
            className="ml-auto size-1.5 shrink-0 rounded-[1px] bg-brand-mark"
          />
        )}
      </button>
    );
    /** Opens and folds the lines of a group. */
    const header = (
      { id, open }: Extract<LaneRow, { open: boolean }>,
      name: string,
      icon?: ReactNode,
    ) => (
      <button
        type="button"
        aria-expanded={open}
        title={open ? copy.collapseGroup : copy.expandGroup}
        onClick={() => fold(id, !open)}
        className={cn(label, picked && !open && "font-medium text-foreground")}
      >
        <ChevronRight
          aria-hidden
          className={cn(
            "transition-transform motion-reduce:transition-none",
            open && "rotate-90",
          )}
        />
        {icon}
        <span className={cn("min-w-0 leading-3", wordy)}>{name}</span>
      </button>
    );
    switch (row.kind) {
      case "presence":
      case "people":
        return (
          <span
            title={row.kind === "presence" ? copy.present : copy.people}
            className="min-w-0 truncate text-[11px] text-muted-foreground [&_svg]:hidden [&_svg]:size-3 group-data-narrow/tracks:[&_svg]:block"
          >
            {row.kind === "presence" ? (
              <UsersRound aria-hidden />
            ) : (
              <Target aria-hidden />
            )}
            <span className={wordy}>
              {row.kind === "presence" ? copy.present : copy.people}
            </span>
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
          row.node.run.role_kind === "participant",
        );
      case "runs":
      case "claims":
        return header(row, total);
      case "agent":
        return header(
          row,
          copy.times(agentName(row.agent), row.nodes.length),
          mark(row.nodes[0].id),
        );
      case "claim":
        return button(
          <Lock aria-hidden />,
          nameOfWork(row.node.claim),
          row.id,
          true,
        );
      case "judge":
        return button(
          <Shield aria-hidden />,
          task.judge,
          row.nodes[row.nodes.length - 1].id,
        );
    }
  },
);

const LaneCells = ({
  row,
  runs,
  story,
  at,
}: {
  row: LaneRow;
  runs: RunNode[];
  story: Story;
  at: number;
}) => {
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
      case "claims":
        return copy.held(heldAt(row.nodes, at).length);
      default:
        return "";
    }
  })();
  return (
    <span className="col-span-2 truncate text-right text-[11px] text-muted-foreground tabular">
      {says}
    </span>
  );
};
const Counts = memo(({ tokens, bytes }: { tokens: number; bytes: number }) => {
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
