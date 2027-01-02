import { Link } from "@tanstack/react-router";
import { line, max } from "d3";
import {
  useLayoutEffect,
  useRef,
  useState,
  type KeyboardEvent,
  type RefObject,
} from "react";
import type { MonitoringRunLink } from "../api/types";
import { Disclosure } from "../components/patterns";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "../components/ui/table";
import { cn } from "../lib/utils";
import { TipCard } from "../tasks/graph/tip";
import { historyOf } from "../tasks/model";
import { useCopy, useI18n } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { monitoringCopy } from "./copy";
import { axisFor, lonely, namedColumns } from "./model";
import { useAgentName } from "./use-agent-name";

type Bucket = { bucket_start: string; bucket_end: string };
export type Series<B> = {
  label: string;
  /** A colour of the design system. */
  color: string;
  dashed?: boolean;
  /** `null` where nothing was measured. */
  value: (bucket: B) => number | null;
};
type ChartProps<B> = {
  title: string;
  buckets: readonly B[];
  /** Bars stand on each other from the first series up. */
  series: readonly Series<B>[];
  shape: "bars" | "lines";
  /** A value in the words of the tooltip and the table. */
  format: (value: number) => string;
  /** The same as short as the axis needs it. */
  tick?: (value: number) => string;
  /** Whether only whole numbers make sense. */
  whole?: boolean;
  /** The Run that a period opens. */
  runOf: (bucket: B) => MonitoringRunLink | null;
};

const HEIGHT = 168;
const PLOT = { top: 8, right: 4, bottom: 22, left: 48 };
/** The room that the time below a column takes. */
const NAME = 64;
const GAP = 2;
const BAR = 24;

/** Values over time; each period leads to the Run that stands out in it. */
export const TimeChart = <B extends Bucket>(props: ChartProps<B>) => {
  const { title, buckets, series, shape, format, whole = false } = props;
  const { tick = format, runOf } = props;
  const copy = useCopy(monitoringCopy);
  const { locale } = useI18n();
  const { workspace } = useWorkspace();
  const agentName = useAgentName();
  const frame = useRef<HTMLDivElement>(null);
  const width = useWidth(frame);
  const [pointed, setPointed] = useState<{
    at: number;
    x: number;
    y: number;
  } | null>(null);

  const rangeOf = useRange(buckets);
  const clock = new Intl.DateTimeFormat(locale, {
    hour: "numeric",
    minute: "2-digit",
  });
  const plot = {
    width: Math.max(0, width - PLOT.left - PLOT.right),
    height: HEIGHT - PLOT.top - PLOT.bottom,
  };
  const column = buckets.length > 0 ? plot.width / buckets.length : 0;
  const highest = max(buckets, (bucket) => {
    const values = series.map(({ value }) => value(bucket) ?? 0);
    return shape === "bars"
      ? values.reduce((sum, value) => sum + value, 0)
      : Math.max(...values);
  });
  const { top, ticks } = axisFor(highest ?? 0, whole);
  const x = (at: number) => PLOT.left + (at + 0.5) * column;
  const y = (value: number) => PLOT.top + plot.height * (1 - value / top);
  const told = (bucket: B) =>
    series.map(({ label, value }) => {
      const found = value(bucket);
      return `${label}: ${found === null ? "–" : format(found)}`;
    });
  const openOf = (link: MonitoringRunLink) =>
    copy.open(link.task_title, agentName(link.agent_id));

  const current = pointed && buckets[pointed.at];
  return (
    <figure className="grid min-w-0 gap-2">
      <Legend {...props} />
      <div
        ref={frame}
        className="relative min-w-0"
        style={{ height: HEIGHT }}
        onPointerLeave={() => setPointed(null)}
      >
        <svg
          aria-hidden
          width={width}
          height={HEIGHT}
          className="absolute inset-0 text-[11px] tabular"
        >
          {ticks.map((value) => (
            <g key={value}>
              <line
                x1={PLOT.left}
                x2={width - PLOT.right}
                y1={y(value)}
                y2={y(value)}
                stroke="var(--border)"
              />
              <text
                x={PLOT.left - 8}
                y={y(value)}
                dy="0.32em"
                textAnchor="end"
                fill="var(--faint)"
              >
                {tick(value)}
              </text>
            </g>
          ))}
          {namedColumns(buckets, column, NAME).map((at) => (
            <text
              key={at}
              x={x(at)}
              y={HEIGHT - 5}
              textAnchor="middle"
              fill="var(--faint)"
            >
              {clock.format(new Date(buckets[at].bucket_start))}
            </text>
          ))}
          {pointed && (
            <rect
              x={x(pointed.at) - column / 2}
              y={PLOT.top}
              width={column}
              height={plot.height}
              fill="var(--accent)"
            />
          )}
          {shape === "bars"
            ? buckets.map((bucket, at) => (
                <Stack
                  key={bucket.bucket_start}
                  bucket={bucket}
                  series={series}
                  center={x(at)}
                  width={Math.max(1, Math.min(BAR, column - GAP))}
                  y={y}
                />
              ))
            : series.map((one) => (
                <Line
                  key={one.label}
                  series={one}
                  values={buckets.map(one.value)}
                  pointed={pointed?.at ?? null}
                  x={x}
                  y={y}
                />
              ))}
        </svg>
        <Columns
          title={title}
          buckets={buckets}
          runOf={runOf}
          nameOf={(bucket, link) =>
            `${rangeOf(bucket)}. ${told(bucket).join(", ")}. ${openOf(link)}`
          }
          point={setPointed}
        />
      </div>
      {current && (
        <TipCard
          tip={{
            x: pointed.x,
            y: pointed.y,
            title: rangeOf(current),
            lines: [
              ...told(current),
              ...[runOf(current)].flatMap((link) =>
                link ? [openOf(link)] : [],
              ),
            ],
          }}
        />
      )}
      <Disclosure summary={`${copy.table}: ${title}`}>
        <div className="max-h-72 overflow-y-auto">
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>{copy.period}</TableHead>
                {series.map(({ label }) => (
                  <TableHead key={label} className="text-right">
                    {label}
                  </TableHead>
                ))}
                <TableHead>{copy.run}</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {[...buckets].reverse().map((bucket) => {
                const link = runOf(bucket);
                return (
                  <TableRow key={bucket.bucket_start}>
                    <TableCell className="whitespace-nowrap">
                      {rangeOf(bucket)}
                    </TableCell>
                    {series.map(({ label, value }) => {
                      const found = value(bucket);
                      return (
                        <TableCell key={label} className="text-right">
                          {found === null ? "–" : format(found)}
                        </TableCell>
                      );
                    })}
                    <TableCell>
                      {link && (
                        <Link
                          {...historyOf(workspace.id, link)}
                          className="underline decoration-border-strong underline-offset-4 hover:text-brand"
                        >
                          {link.task_title}, {agentName(link.agent_id)}
                        </Link>
                      )}
                    </TableCell>
                  </TableRow>
                );
              })}
            </TableBody>
          </Table>
        </div>
      </Disclosure>
    </figure>
  );
};

/**
 * Tells the series apart in words. One alone is named by the title and keeps
 * the place free, so that plots side by side stand level.
 */
const Legend = <B,>({ series, shape }: ChartProps<B>) => {
  if (series.length < 2) return <div aria-hidden className="h-4" />;
  return (
    <ul className="flex min-h-4 flex-wrap gap-x-4 gap-y-1 text-xs text-muted-foreground">
      {series.map(({ label, color, dashed }) => (
        <li key={label} className="flex items-center gap-1.5">
          <svg aria-hidden width={shape === "bars" ? 10 : 18} height={10}>
            {shape === "bars" ? (
              <rect width={10} height={10} rx={2} fill={color} />
            ) : (
              <line
                x2={18}
                y1={5}
                y2={5}
                stroke={color}
                strokeWidth={2}
                strokeDasharray={dashed ? "5 3" : undefined}
              />
            )}
          </svg>
          {label}
        </li>
      ))}
    </ul>
  );
};

/** One period as a bar; only its upper end is round. */
const Stack = <B,>({
  bucket,
  series,
  center,
  width,
  y,
}: {
  bucket: B;
  series: readonly Series<B>[];
  center: number;
  width: number;
  y: (value: number) => number;
}) => {
  const parts: { color: string; from: number; to: number }[] = [];
  let sum = 0;
  for (const { color, value } of series) {
    const more = value(bucket) ?? 0;
    if (more <= 0) continue;
    parts.push({ color, from: sum, to: sum + more });
    sum += more;
  }
  return parts.map(({ color, from, to }, index) => {
    const isLast = index === parts.length - 1;
    const bottom = y(from);
    // However little it is, it has to show.
    const height = Math.max(1, bottom - y(to) - (isLast ? 0 : GAP));
    const round = isLast ? Math.min(4, width / 2, height) : 0;
    const left = center - width / 2;
    return (
      <path
        key={color}
        fill={color}
        d={`M${left},${bottom}v${round - height}q0,${-round} ${round},${-round}h${width - 2 * round}q${round},0 ${round},${round}v${height - round}z`}
      />
    );
  });
};

/** A line that breaks where nothing was measured. */
const Line = <B,>({
  series: { color, dashed },
  values,
  pointed,
  x,
  y,
}: {
  series: Series<B>;
  values: readonly (number | null)[];
  pointed: number | null;
  x: (at: number) => number;
  y: (value: number) => number;
}) => {
  const path = line<number | null>()
    .defined((value) => value !== null)
    .x((_, at) => x(at))
    .y((value) => y(value ?? 0));
  const marked = new Set(lonely(values));
  if (pointed !== null) marked.add(pointed);
  return (
    <>
      <path
        d={path(values) ?? undefined}
        fill="none"
        stroke={color}
        strokeWidth={2}
        strokeLinejoin="round"
        strokeDasharray={dashed ? "5 3" : undefined}
      />
      {[...marked].map((at) => {
        const value = values[at] ?? null;
        return (
          value !== null && (
            <rect
              key={at}
              x={x(at) - 4}
              y={y(value) - 4}
              width={8}
              height={8}
              rx={2}
              fill={color}
              stroke="var(--background)"
              strokeWidth={2}
            />
          )
        );
      })}
    </>
  );
};

/**
 * A place to point at and to press for every period, as high as the plot. One
 * of them takes part in the order of the Tab key; arrows go to the others.
 */
const Columns = <B extends Bucket>({
  title,
  buckets,
  runOf,
  nameOf,
  point,
}: {
  title: string;
  buckets: readonly B[];
  runOf: (bucket: B) => MonitoringRunLink | null;
  nameOf: (bucket: B, link: MonitoringRunLink) => string;
  point: (pointed: { at: number; x: number; y: number } | null) => void;
}) => {
  const { workspace } = useWorkspace();
  const box = useRef<HTMLDivElement>(null);
  const links = buckets.map(runOf);
  const open = links.flatMap((link, at) => (link ? [at] : []));
  const [chosen, setChosen] = useState<number | null>(null);
  // The latest period is what people look for first.
  const reached =
    chosen !== null && open.includes(chosen) ? chosen : open.at(-1);
  const go = (event: KeyboardEvent, at: number) => {
    const here = open.indexOf(at);
    const next = {
      ArrowLeft: open[here - 1],
      ArrowRight: open[here + 1],
      Home: open[0],
      End: open.at(-1),
    }[event.key];
    if (next === undefined) return;
    event.preventDefault();
    const target = box.current?.children[next];
    if (target instanceof HTMLElement) target.focus();
  };
  return (
    <div
      ref={box}
      role="group"
      aria-label={title}
      className="absolute flex"
      style={PLOT}
    >
      {buckets.map((bucket, at) => {
        const link = links[at];
        const place = {
          className: cn(
            "h-full min-w-0 flex-1 rounded-sm",
            link && "focus-visible:ring-2 focus-visible:ring-ring",
          ),
          onPointerMove: ({
            clientX,
            clientY,
          }: {
            clientX: number;
            clientY: number;
          }) => point({ at, x: clientX, y: clientY }),
        };
        if (!link)
          return <span key={bucket.bucket_start} aria-hidden {...place} />;
        return (
          <Link
            key={bucket.bucket_start}
            {...historyOf(workspace.id, link)}
            {...place}
            aria-label={nameOf(bucket, link)}
            tabIndex={at === reached ? 0 : -1}
            onKeyDown={(event) => go(event, at)}
            onFocus={({ currentTarget }) => {
              setChosen(at);
              const { left, top, width } =
                currentTarget.getBoundingClientRect();
              point({ at, x: left + width / 2, y: top });
            }}
            onBlur={() => point(null)}
          />
        );
      })}
    </div>
  );
};

/** A period in words, with its day where the chart covers more than one. */
const useRange = (buckets: readonly Bucket[]): ((bucket: Bucket) => string) => {
  const { locale } = useI18n();
  const first = buckets[0];
  const final = buckets.at(-1);
  const sameDay =
    !first ||
    !final ||
    new Date(first.bucket_start).toDateString() ===
      new Date(final.bucket_end).toDateString();
  const format = new Intl.DateTimeFormat(locale, {
    ...(!sameDay && { month: "numeric", day: "numeric" }),
    hour: "numeric",
    minute: "2-digit",
  });
  return ({ bucket_start, bucket_end }) =>
    format.formatRange(new Date(bucket_start), new Date(bucket_end));
};

const useWidth = (element: RefObject<HTMLElement | null>): number => {
  const [width, setWidth] = useState(0);
  useLayoutEffect(() => {
    const target = element.current;
    if (!target) return;
    const measure = () => setWidth(target.clientWidth);
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(target);
    return () => observer.disconnect();
  }, [element]);
  return width;
};
