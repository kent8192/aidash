import { PanelLeftClose, PanelLeftOpen } from "lucide-react";
import {
  memo,
  useCallback,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type CSSProperties,
  type PointerEvent,
} from "react";
import { cn } from "../../lib/utils";
import { useCopy, useI18n } from "../../ui";
import { axisOf, type Axis, type Stretch } from "./axis";
import type { Picked } from "./canvas";
import { graphCopy } from "./copy";
import { columns, Lane } from "./lane";
import { rowsOf, ticksOf, type Folds } from "./lanes";
import type { Layer, Story } from "./story";
import { TipCard } from "./tip";
import { useLaneTip } from "./use-lane-tip";
import type { Words } from "./words";

const HEAD = 46;
const TRACK = 34;
/** Half of the thumb of the seek bar, which reaches over both ends. */
const THUMB = 7;

/** What went on when, line by line, with the bar that moves through it. */
export const Tracks = ({
  story,
  stretches,
  words,
  at,
  until,
  open,
  shown,
  picked,
  pick,
  seek,
  live,
}: {
  story: Story;
  stretches: readonly Stretch[];
  words: Words;
  at: number;
  /** The last moment that can be shown. */
  until: number;
  open: boolean;
  shown: ReadonlySet<Layer>;
  picked: Picked | null;
  pick: (picked: Picked) => void;
  seek: (at: number) => void;
  live: () => void;
}) => {
  const copy = useCopy(graphCopy);
  const [plot, setPlot] = useState({ left: 0, width: 0 });
  const cell = useRef<HTMLDivElement>(null);
  useLayoutEffect(() => {
    const element = cell.current;
    if (!element) return;
    const measure = () =>
      setPlot((known) => {
        const { offsetLeft: left, clientWidth: width } = element;
        return known.left === left && known.width === width
          ? known
          : { left, width };
      });
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(element);
    return () => observer.disconnect();
  }, []);

  const [folds, setFolds] = useState<Folds>(new Map());
  const fold = useCallback(
    (id: string, open: boolean) =>
      setFolds((known) => new Map(known).set(id, open)),
    [],
  );
  const [narrow, setNarrow] = useState(false);
  const Panel = narrow ? PanelLeftOpen : PanelLeftClose;
  const panel = narrow ? copy.expandSidebar : copy.collapseSidebar;
  const rows = useMemo(() => rowsOf(story, folds), [story, folds]);
  const { from } = story;
  const { left, width } = plot;
  // A Task that just started would jump about on a line of a few seconds.
  const end = Math.max(until, from + (open ? 30_000 : 1_000));
  const axis = useMemo(
    () => axisOf(stretches, from, end, width),
    [stretches, from, end, width],
  );
  const events = useMemo(
    () => story.events.filter(({ layer }) => shown.has(layer)),
    [story, shown],
  );
  const head = axis.x(at);
  const goTo = (x: number) => {
    // The far end is where the Task goes on.
    if (open && x >= axis.x(until) - 1) live();
    else seek(axis.at(x));
  };

  const [hover, setHover] = useState<{
    row: string;
    x: number;
    clientX: number;
    clientY: number;
  }>();
  const placeOf = (event: PointerEvent<HTMLDivElement>) =>
    event.clientX - event.currentTarget.getBoundingClientRect().left - left;
  const row = hover && rows.find(({ id }) => id === hover.row);
  const tip = useLaneTip(story, words, axis);
  return (
    <div
      data-narrow={narrow || undefined}
      style={{ "--lane-names": narrow ? "36px" : "132px" } as CSSProperties}
      className="group/tracks max-h-[46%] shrink-0 overflow-y-auto overscroll-contain border-t border-border"
    >
      <div className={cn(columns, "sticky top-0 z-10 bg-background")}>
        <div className="flex min-w-0 items-center gap-1">
          <button
            type="button"
            aria-expanded={!narrow}
            aria-label={panel}
            title={panel}
            onClick={() => setNarrow(!narrow)}
            className="-ml-1.5 grid size-7 shrink-0 place-items-center rounded-md text-faint transition-colors hover:bg-accent hover:text-foreground [&_svg]:size-3.5"
          >
            <Panel aria-hidden />
          </button>
          {!narrow && (
            <p className="grid min-w-0">
              <time className="truncate font-mono text-xs tabular">
                {words.clock(at)}
              </time>
              <span className="truncate text-[11px] text-faint">
                {words.elapsed(at)}
              </span>
            </p>
          )}
        </div>
        <div ref={cell} className="relative" style={{ height: HEAD }}>
          <SeekScale axis={axis} events={events} />
          <span
            aria-hidden
            className="absolute left-0 h-0.5 rounded-full bg-foreground"
            style={{ top: TRACK - 1, width: head }}
          />
          <input
            type="range"
            aria-label={copy.time}
            aria-valuetext={`${words.clock(at)}, ${words.elapsed(at)}`}
            min={0}
            max={Math.max(1, width)}
            step="any"
            value={head}
            onChange={(event) => goTo(Number(event.currentTarget.value))}
            className="task-seek absolute"
            style={{
              top: TRACK - 10,
              left: -THUMB,
              width: `calc(100% + ${2 * THUMB}px)`,
            }}
          />
        </div>
        <span className="self-end pb-1 text-right text-[11px] text-faint">
          {copy.tokensHead}
        </span>
        <span className="self-end pb-1 text-right text-[11px] text-faint">
          {copy.readHead}
        </span>
      </div>
      <div
        role="group"
        aria-label={copy.tracks}
        className="relative touch-pan-y pb-1"
        onPointerDown={(event) => {
          const x = placeOf(event);
          if (event.button !== 0 || x < 0 || x > width) return;
          event.currentTarget.setPointerCapture(event.pointerId);
          goTo(x);
        }}
        onPointerMove={(event) => {
          const x = placeOf(event);
          const lane =
            event.target instanceof Element
              ? event.target.closest<HTMLElement>("[data-row]")
              : null;
          if (event.currentTarget.hasPointerCapture(event.pointerId)) {
            goTo(Math.min(width, Math.max(0, x)));
            setHover(undefined);
          } else if (
            event.pointerType === "touch" ||
            !lane?.dataset.row ||
            x < 0 ||
            x > width
          )
            setHover(undefined);
          else
            setHover({
              row: lane.dataset.row,
              x,
              clientX: event.clientX,
              clientY: event.clientY,
            });
        }}
        onPointerLeave={() => setHover(undefined)}
      >
        {rows.map((entry) => (
          <Lane
            key={entry.id}
            row={entry}
            axis={axis}
            story={story}
            at={at}
            until={until}
            shown={shown}
            picked={picked}
            pick={pick}
            fold={fold}
          />
        ))}
        <span
          aria-hidden
          className="pointer-events-none absolute inset-y-0 bg-background/65"
          style={{ left: left + head, width: Math.max(0, width - head) }}
        />
        <span
          aria-hidden
          className="pointer-events-none absolute inset-y-0 -ml-px w-0.5 bg-foreground/70"
          style={{ left: left + head }}
        />
        {hover && (
          <span
            aria-hidden
            className="pointer-events-none absolute inset-y-0 w-px bg-faint"
            style={{ left: left + hover.x }}
          />
        )}
      </div>
      <Legend />
      {hover && row && (
        <TipCard
          tip={{
            x: hover.clientX,
            y: hover.clientY,
            ...tip(row, axis.at(hover.x)),
          }}
        />
      )}
    </div>
  );
};

/** The times of day, the pauses and the events along the seek bar. */
const SeekScale = memo(
  ({ axis, events }: { axis: Axis; events: Story["events"] }) => {
    const { locale } = useI18n();
    const { width, marks, folds } = axis;
    const seconds = marks.some(
      ({ at }, index) => index > 0 && at - marks[index - 1].at < 60_000,
    );
    const time = new Intl.DateTimeFormat(locale, {
      hour: "numeric",
      minute: "2-digit",
      second: seconds ? "2-digit" : undefined,
    });
    return (
      <svg
        aria-hidden
        width={width}
        height={HEAD}
        className="absolute inset-0 overflow-visible"
      >
        {marks.map(({ at, x, anchor }) => (
          <g key={at}>
            <path d={`M${x} 18v5`} className="stroke-border-strong" />
            <text
              x={x}
              y={12}
              textAnchor={anchor}
              className="fill-faint font-mono text-[10px]"
            >
              {time.format(at)}
            </text>
          </g>
        ))}
        <path
          d={`M0 ${TRACK}H${width}`}
          strokeWidth={2}
          className="stroke-border-strong"
        />
        {folds.map((fold) => {
          const x = (axis.x(fold.from) + axis.x(fold.until)) / 2;
          return (
            <g key={fold.from}>
              <path
                d={`M${x} ${TRACK - 4}v8`}
                strokeWidth={6}
                className="stroke-background"
              />
              <path
                d={`M${x - 5} ${TRACK + 4}l4 -8M${x + 1} ${TRACK + 4}l4 -8`}
                className="stroke-faint"
              />
            </g>
          );
        })}
        {[...ticksOf(events, axis, TRACK)].map(([layer, path]) => (
          <path
            key={layer}
            d={path}
            strokeWidth={1.5}
            className={`layer-${layer} fill-(--layer) stroke-background`}
            paintOrder="stroke"
          />
        ))}
      </svg>
    );
  },
);

const Legend = () => {
  const copy = useCopy(graphCopy);
  const samples = [
    ["active", "h-[7px] bg-brand-mark"],
    ["tool", "h-[5px] bg-(--graph-tool)"],
    ["done", "h-[7px] bg-brand-mark/50"],
    ["refused", "h-[9px] bg-destructive"],
    ["waiting", "h-[3px] bg-warning"],
  ] as const;
  return (
    <ul
      aria-label={copy.barsLabel}
      className="flex flex-wrap gap-x-4 gap-y-1 px-4 pb-3 pt-1 text-[11px] text-faint md:px-6"
    >
      {samples.map(([kind, look]) => (
        <li key={kind} className="flex items-center gap-1.5">
          <span aria-hidden className={cn("w-3", look)} />
          {copy.bars[kind]}
        </li>
      ))}
    </ul>
  );
};
