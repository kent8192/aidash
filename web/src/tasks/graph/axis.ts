import { bisector, pairs, scaleLinear, scaleTime, sum } from "d3";
import type { Story } from "./story.ts";

/** A stretch of time; one that is not over yet ends at `Infinity`. */
export type Stretch = { from: number; until: number };

/** Two things this close to each other make one stretch. */
const BREATH = 1000;

/** When anything went on in the Task: events, calls and tools. */
export const stretchesOf = ({ runs, events }: Story): Stretch[] => {
  const all = [
    ...events.map(({ at }) => ({ from: at, until: at })),
    ...runs.flatMap(({ turns, steps }) =>
      [...turns, ...steps.filter(({ kind }) => kind === "tool_call")].map(
        ({ from, until }) => ({ from, until: until ?? Infinity }),
      ),
    ),
  ].sort((left, right) => left.from - right.from);
  const stretches: Stretch[] = [];
  for (const next of all) {
    const last = stretches.at(-1);
    if (last && next.from <= last.until + BREATH)
      last.until = Math.max(last.until, next.until);
    else stretches.push({ ...next });
  }
  return stretches;
};

const byStart = bisector(({ from }: Stretch) => from);
/** When the next thing happens; `null` while something goes on. */
export const quietUntil = (
  stretches: readonly Stretch[],
  at: number,
  end: number,
): number | null => {
  const next = byStart.right(stretches, at);
  const current = stretches[next - 1];
  if (current && at < current.until) return null;
  return stretches[next]?.from ?? end;
};

/** Where each moment of the Task stands on a line. */
export type Axis = {
  width: number;
  x: (at: number) => number;
  /** The moment at some place, the other way around. */
  at: (x: number) => number;
  /** Long pauses, drawn much shorter than they were. */
  folds: Stretch[];
  marks: Mark[];
};
/** A time written on the axis. At the left edge its text starts at the mark. */
type Mark = { at: number; x: number; anchor: "start" | "middle" };

/** A shorter pause is part of the work. */
const LEAST_PAUSE = 60_000;
/** A pause gets folded when it is this long, compared with all of the work. */
const LONG = 0.3;
/** How much room a folded pause takes, and all of them together at most. */
const FOLD = 0.06;
const FOLDS = 0.4;
const MARK_EVERY = 96;
/** A little more than the longest time, which has seconds and `AM`. */
const MARK_GAP = 76;
const EDGE = MARK_GAP / 2;

/**
 * Lays the time of a Task along a line. A Task can wait a night for an answer,
 * and nobody could see the minutes of work around it if every hour took the
 * same room.
 */
export const axisOf = (
  stretches: readonly Stretch[],
  from: number,
  until: number,
  width: number,
): Axis => {
  const known = stretches.filter((stretch) => stretch.from < until);
  const pauses = pairs([
    { from, until: from },
    ...known,
    { from: until, until },
  ])
    .map(([before, after]) => ({
      from: Math.min(before.until, until),
      until: after.from,
    }))
    .filter((pause) => pause.until - pause.from > LEAST_PAUSE);
  const lengthOf = (pause: Stretch) => pause.until - pause.from;
  const work = until - from - sum(pauses, lengthOf);
  const folds = pauses.filter((pause) => lengthOf(pause) > work * LONG);
  const shown = until - from - sum(folds, lengthOf);
  const fold = Math.max(1, Math.min(FOLD, FOLDS / folds.length) * shown);

  const domain = [from];
  const places = [0];
  const upTo = (at: number, length: number) => {
    domain.push(at);
    places.push(places[places.length - 1] + length);
  };
  for (const pause of folds) {
    upTo(pause.from, pause.from - domain[domain.length - 1]);
    upTo(pause.until, fold);
  }
  upTo(until, until - domain[domain.length - 1]);
  const all = places[places.length - 1] || 1;
  const scale = scaleLinear()
    .domain(domain)
    .range(places.map((place) => (place / all) * width))
    .clamp(true);

  const marks: Mark[] = [];
  const mark = (at: number, x: number) =>
    marks.push({ at, x, anchor: x < EDGE ? "start" : "middle" });
  /** The last mark that tells when it went on. */
  let resumed: number | null = null;
  for (let index = 0; index < domain.length - 1; index += 2) {
    const [start, end] = [domain[index], domain[index + 1]];
    const room = scale(end) - scale(start);
    const round = scaleTime([start, end], [0, room])
      .ticks(Math.max(1, Math.floor(room / MARK_EVERY)))
      .map(Number);
    const near = (x: number) => {
      const last = marks.at(-1);
      const gap = last?.anchor === "start" ? 1.5 * MARK_GAP : MARK_GAP;
      return last && x - last.x < gap ? last : undefined;
    };
    // After a pause, people want to know when it went on. That says more than
    // the last minute before the pause.
    if (index > 0 && scale(start) <= width - EDGE) {
      const last = near(scale(start));
      if (last && last.at !== resumed) marks.pop();
      if (!near(scale(start))) {
        mark(start, scale(start));
        resumed = start;
      }
    }
    for (const at of round) {
      const x = scale(at);
      if (!near(x) && x <= width - EDGE) mark(at, x);
    }
  }
  return {
    width,
    x: (at) => scale(at),
    at: (x) => scale.invert(x),
    folds,
    marks,
  };
};
