import {
  useEffect,
  useEffectEvent,
  useImperativeHandle,
  useLayoutEffect,
  useMemo,
  useReducer,
  useRef,
  useState,
  type Ref,
  type SetStateAction,
} from "react";
import { Loaded } from "../../components/form";
import { cn } from "../../lib/utils";
import { useCopy } from "../../ui";
import { useNow } from "../../use-now";
import { useTask } from "../context";
import { quietUntil, stretchesOf } from "./axis";
import {
  createCanvas,
  type Canvas,
  type Frame,
  type Picked,
  type Scene,
} from "./canvas";
import { castOf } from "./cast";
import { pill, Toolbar, Transport } from "./controls";
import { graphCopy } from "./copy";
import { Details } from "./details";
import { DetailsPlace } from "./details-place";
import "./graph.css";
import { wireFades, type WireFade } from "./fading";
import type { Point } from "./layout";
import { lookOf } from "./look";
import {
  momentOf,
  opening,
  playbackAfter,
  type Playback,
  type PlaybackAction,
  type Reel,
} from "./playback";
import {
  isStop,
  layers,
  tell,
  type Layer,
  type Records,
  type StoryEvent,
} from "./story";
import { TipCard } from "./tip";
import { Tracks } from "./tracks";
import { last } from "./turns";
import type { useFeed } from "./use-feed";
import { useWords } from "./words";

type GraphProps = {
  /** Where the details of a picked node go; `null` without room for them. */
  pane: HTMLElement | null;
  picked: Picked | null;
  setPicked: (picked: SetStateAction<Picked | null>) => void;
};

/** The Task as a picture that moves: live while it goes on, or replayed. */
export const GraphView = ({
  feed,
  ...props
}: GraphProps & { feed: ReturnType<typeof useFeed> }) => {
  const { timeline, records, streaming } = feed;
  if (!records)
    return (
      <div className="px-4 py-4 md:px-6">
        <Loaded query={timeline}>{() => null}</Loaded>
      </div>
    );
  return <Graph records={records} streaming={streaming} {...props} />;
};

const Graph = ({
  records,
  streaming,
  pane,
  picked,
  setPicked,
}: GraphProps & { records: Records; streaming: boolean }) => {
  const copy = useCopy(graphCopy);
  const { engineOf } = useTask();
  const story = useMemo(() => tell(records), [records]);
  const cast = useMemo(() => castOf(story), [story]);
  const stretches = useMemo(() => stretchesOf(story), [story]);
  const words = useWords(story);

  const open = story.closed === null;
  const now = useNow(open ? 1_000 : 60_000);
  const until = open ? Math.max(now, story.until) : story.until;
  const reel: Reel = {
    from: story.from,
    until,
    open,
    quietUntil: (at) => quietUntil(stretches, at, until),
  };
  const [playback, move] = useReducer(
    (
      state: Playback,
      { action, reel }: { action: PlaybackAction; reel: Reel },
    ) => playbackAfter(state, action, reel),
    reel,
    opening,
  );
  const act = (action: PlaybackAction) => move({ action, reel });
  const at = momentOf(playback, reel);
  // There is nothing to follow any more once the Task has ended.
  const live = playback.mode === "live" && open;
  const shownPlayback: Playback =
    playback.mode === "live" && !open
      ? { mode: "replay", speed: playback.speed, at, playing: false }
      : playback;
  const playing = playback.mode === "replay" && playback.playing;

  const [shown, setShown] = useState<ReadonlySet<Layer>>(() => new Set(layers));
  const [ghosts, setGhosts] = useState(false);
  const [wireFade, setWireFade] = useState<WireFade>("m1");
  /** Whether details without a place of their own open above the screen. */
  const [raised, setRaised] = useState(picked !== null);
  const [known, setKnown] = useState(picked);
  if (picked !== known) {
    setKnown(picked);
    // The address can lead to a Run as well, even to one that joins later.
    if (picked && "id" in picked) setRaised(true);
  }
  const [pointed, setPointed] = useState<(Point & { on: Picked }) | null>(null);

  const view = useRef<View>(null);
  const events = useMemo(
    () =>
      story.events.filter((event) => isStop(event) && shown.has(event.layer)),
    [story, shown],
  );
  const pickedEvent = picked && "event" in picked ? picked.event : null;
  const standing = pickedEvent
    ? events.findIndex(({ id }) => id === pickedEvent.id)
    : -1;
  const previous =
    standing >= 0
      ? events[standing - 1]
      : last(events, (event) => event.at < at || (live && event.at <= at));
  const next =
    standing >= 0
      ? events[standing + 1]
      : events.find((event) => event.at > at);

  const pick = (wanted: Picked | null) => {
    setPointed(null);
    setRaised(wanted !== null);
    setPicked((known) => (known && same(known, wanted) ? null : wanted));
  };
  const goTo = (event: StoryEvent) => {
    act({ do: "halt", at: event.at });
    setPicked({ event });
    setRaised(false);
  };
  /** A moment that someone chose tells more than the event they came from. */
  const travel = (action: PlaybackAction) => {
    act(action);
    if (pickedEvent && action.do !== "speed") setPicked(null);
  };
  const toggle = (layer: Layer) =>
    setShown((known) => {
      const wanted = new Set(known);
      if (!wanted.delete(layer)) wanted.add(layer);
      return wanted;
    });

  const tick = useEffectEvent((elapsed: number) =>
    act({ do: "tick", elapsed }),
  );
  useEffect(() => {
    if (!playing) return;
    let before = performance.now();
    const step = (time: number) => {
      tick(time - before);
      before = time;
      frame = requestAnimationFrame(step);
    };
    let frame = requestAnimationFrame(step);
    return () => cancelAnimationFrame(frame);
  }, [playing]);

  const press = useEffectEvent((event: KeyboardEvent) => {
    if (!isForGraph(event)) return;
    switch (event.key) {
      case " ":
        travel({ do: "toggle" });
        break;
      case "ArrowLeft":
        if (previous) goTo(previous);
        break;
      case "ArrowRight":
        if (next) goTo(next);
        else if (open) travel({ do: "live" });
        break;
      case "Escape":
        if (!picked) return;
        setPicked(null);
        break;
      default:
        return;
    }
    event.preventDefault();
  });
  useEffect(() => {
    const listen = (event: KeyboardEvent) => press(event);
    window.addEventListener("keydown", listen);
    return () => window.removeEventListener("keydown", listen);
  }, []);

  const { speed } = playback;
  const scene = useMemo(
    (): Scene => ({ story, cast, words, engineOf }),
    [story, cast, words, engineOf],
  );
  const frame: Frame = {
    at,
    glow: live ? 20_000 : Math.min(90_000, Math.max(20_000, speed * 1_500)),
    moving: live || playing,
    shown,
    ghosts: ghosts && !live,
    wireTtlMs: wireFades[wireFade],
    picked,
  };
  const latest =
    pickedEvent ?? last(events, (event) => event.at <= at) ?? story.events[0];

  // Words on the move cannot be read faster than this anyway.
  const calm = playing ? Math.floor(at / (speed * 250)) * speed * 250 : at;
  const details = picked && (
    <Details
      key={"id" in picked ? picked.id : picked.event.id}
      picked={picked}
      story={story}
      cast={cast}
      words={words}
      at={Math.max(story.from, calm)}
      live={live}
      pick={pick}
      goTo={goTo}
      close={() => setPicked(null)}
    />
  );
  return (
    <div className="flex min-h-0 flex-1 flex-col overflow-y-auto">
      <Toolbar
        story={story}
        at={at}
        shown={shown}
        toggle={toggle}
        wireFade={wireFade}
        setWireFade={setWireFade}
        view={{
          zoomBy: (factor) => view.current?.zoomBy(factor),
          fit: () => view.current?.fit(),
        }}
      />
      <Picture
        ref={view}
        scene={scene}
        frame={frame}
        pick={pick}
        point={setPointed}
      />
      <div className="flex min-h-9 shrink-0 items-center justify-between gap-x-4 px-4 py-1 text-xs md:px-6">
        {latest && (
          <p
            aria-live={pickedEvent ? "polite" : "off"}
            className="min-w-0 truncate"
          >
            <time className="mr-2 font-mono text-[11px] text-faint tabular">
              {words.clock(latest.at)}
            </time>
            {words.title(latest)}
          </p>
        )}
        {live
          ? !streaming && (
              <p role="status" className="shrink-0 text-warning">
                {copy.polling}
              </p>
            )
          : at < until && (
              <button
                type="button"
                aria-pressed={ghosts}
                onClick={() => setGhosts(!ghosts)}
                className={cn(pill, "-mr-2")}
              >
                {copy.ghosts}
              </button>
            )}
      </div>
      <Transport
        story={story}
        playback={shownPlayback}
        open={open}
        atEnd={at >= until}
        act={travel}
        previous={previous}
        next={next}
        goTo={goTo}
      />
      <Tracks
        story={story}
        stretches={stretches}
        words={words}
        at={at}
        until={until}
        open={open}
        shown={shown}
        picked={picked}
        pick={pick}
        seek={(moment) => travel({ do: "seek", at: moment })}
        live={() => travel({ do: "live" })}
      />
      {pointed && <PointedCard scene={scene} at={at} pointed={pointed} />}
      {details && (
        <DetailsPlace pane={pane} raised={raised} setRaised={setRaised}>
          {details}
        </DetailsPlace>
      )}
    </div>
  );
};

const same = (known: Picked, wanted: Picked | null): boolean =>
  !!wanted &&
  ("id" in known
    ? "id" in wanted && wanted.id === known.id
    : "event" in wanted && wanted.event.id === known.event.id);

/** Where keys have a meaning of their own. */
const TYPING =
  "input:not(.task-seek), textarea, select, [contenteditable=true], [role=dialog], [role=menu], [role=listbox], [role=tablist], [role=radiogroup]";
const PRESSED = "button, a, summary, [role=button]";
const isForGraph = (event: KeyboardEvent): boolean => {
  const { target, key } = event;
  if (event.defaultPrevented || event.altKey || event.ctrlKey || event.metaKey)
    return false;
  if (!(target instanceof Element)) return true;
  return !target.closest(TYPING) && !(key === " " && target.closest(PRESSED));
};

/** How near the picture is looked at. */
type View = Pick<Canvas, "zoomBy" | "fit">;

/** The place where the canvas draws; React keeps out of what is inside. */
const Picture = ({
  ref,
  scene,
  frame,
  pick,
  point,
}: {
  ref: Ref<View>;
  scene: Scene;
  frame: Frame;
  pick: (picked: Picked | null) => void;
  point: (at: (Point & { on: Picked }) | null) => void;
}) => {
  const copy = useCopy(graphCopy);
  const root = useRef<SVGSVGElement>(null);
  const drawn = useRef<Canvas>(null);
  useImperativeHandle(ref, () => ({
    zoomBy: (factor) => drawn.current?.zoomBy(factor),
    fit: () => drawn.current?.fit(),
  }));
  const onPick = useEffectEvent(pick);
  const onPoint = useEffectEvent(point);
  useLayoutEffect(() => {
    const element = root.current;
    const around = element?.parentElement;
    if (!element || !around) return;
    const canvas = createCanvas(element, {
      pick: (picked) => onPick(picked),
      point: (at) => onPoint(at),
    });
    drawn.current = canvas;
    const measure = () =>
      canvas.resize({ width: around.clientWidth, height: around.clientHeight });
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(around);
    return () => {
      observer.disconnect();
      canvas.destroy();
      drawn.current = null;
    };
  }, []);
  useLayoutEffect(() => drawn.current?.show(scene), [scene]);
  useLayoutEffect(() => drawn.current?.frame(frame));
  return (
    <div className="relative min-h-60 flex-1 overflow-hidden">
      <svg
        ref={root}
        role="group"
        aria-label={copy.graph}
        className="task-graph absolute inset-0 size-full"
      />
    </div>
  );
};

/** What the pointer rests on in the picture. */
const PointedCard = ({
  scene: { story, cast, words },
  at,
  pointed: { on, x, y },
}: {
  scene: Scene;
  at: number;
  pointed: Point & { on: Picked };
}) => {
  if ("event" in on)
    return (
      <TipCard
        tip={{
          x,
          y,
          time: words.clock(on.event.at),
          title: words.title(on.event),
          lines: [],
        }}
      />
    );
  const figure = cast.figures.find(({ id }) => id === on.id);
  if (!figure) return null;
  const entered = figure.born <= at;
  const look = lookOf(figure, Math.max(at, figure.born), story);
  const note = words.note(figure, look, at);
  const state = words.state(figure, look, at);
  return (
    <TipCard
      tip={{
        x,
        y,
        title: words.name(figure, look),
        lines: entered
          ? [...new Set([state, note])].filter(Boolean)
          : [words.later],
      }}
    />
  );
};
