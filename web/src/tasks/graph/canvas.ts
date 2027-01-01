import {
  bisectRight,
  drag,
  easeCubicOut,
  mean,
  select,
  timer,
  zoom,
  zoomIdentity,
  zoomTransform,
  type Selection,
  type Timer,
} from "d3";
import type { RunEngine } from "../context";
import { lastOn, type Cast, type Figure, type Link } from "./cast";
import {
  areaOf,
  boxOf,
  layoutOf,
  meet,
  WAY,
  wayOf,
  type Area,
  type Box,
  type End,
  type Layout,
  type Place,
  type Point,
} from "./layout";
import {
  drawBack,
  drawDefinitions,
  drawShare,
  drawFigure,
  drawHub,
  drawLabel,
  drawLease,
  measurer,
  numberOn,
  partOf,
} from "./drawing";
import { isFaded } from "./fading";
import { badgeOf, lookOf, stateOf } from "./look";
import { badges, glyphs } from "./marks";
import { presentAt } from "./moment";
import {
  layerOf,
  TASK,
  type Layer,
  type Story,
  type StoryEvent,
} from "./story";
import type { Words } from "./words";

/** What a person looks at: a node, a cluster, or something that happened. */
export type Picked = { id: string } | { event: StoryEvent };
export type Scene = {
  story: Story;
  cast: Cast;
  words: Words;
  engineOf: (run: string) => RunEngine | null;
};
export type Frame = {
  at: number;
  /** For how long something stays lit after it happened. */
  glow: number;
  /** Whether time passes, so that what is lit may move. */
  moving: boolean;
  shown: ReadonlySet<Layer>;
  /** Draws what enters later faintly. */
  ghosts: boolean;
  /** How long a line stays once it is over; `null` keeps it. */
  wireTtlMs: number | null;
  picked: Picked | null;
};
type Hands = {
  pick: (picked: Picked | null) => void;
  /** What the pointer rests on, and where in the window that is. */
  point: (at: (Point & { on: Picked }) | null) => void;
};
export type Canvas = {
  show: (scene: Scene) => void;
  frame: (frame: Frame) => void;
  resize: (size: { width: number; height: number }) => void;
  zoomBy: (factor: number) => void;
  /** Shows everything again, where the layout puts it. */
  fit: () => void;
  destroy: () => void;
};

type Actor = {
  figure: Figure;
  place: Place;
  box: Box;
  /** It leaves its place while it glides, and for good once it was dragged. */
  x: number;
  y: number;
  dragged: boolean;
  /** What was drawn last, so that nothing is drawn twice. */
  outline: string;
  state: string;
  visible: boolean;
};
type Wire = { link: Link; way: Point[]; state: string };
/** A link on which something happened just now, or that was picked. */
type Lit = {
  wire: Wire;
  heat: number;
  events: StoryEvent[];
  picked: boolean;
  dim: boolean;
};
type Nodes<Datum> = Selection<SVGGElement, Datum, SVGGElement, unknown>;

/** The figures whose rim is about as far away in every direction. */
const ROUND: ReadonlySet<string> = new Set([
  "judge",
  "candidate",
  "question",
  "consent",
]);
const GLIDE_MS = 420;
/** How long a spark takes from one end of a link to the other. */
const SPARK_MS = 1500;
const SPARKS = 2;
const SPARK = 4.4;
/** More words than this beside the links would hide them. */
const MOST_VERBS = 7;
/** Where a word may stand on its way, the best place first. */
const VERB_SPOTS = [0.5, 0.4, 0.6, 0.3, 0.7, 0.2, 0.8];

/** Draws a Task into an empty `<svg>`, which belongs to it until `destroy`. */
export const createCanvas = (root: SVGSVGElement, hands: Hands): Canvas => {
  const calm = window.matchMedia("(prefers-reduced-motion: reduce)");
  const measure = measurer(root);
  const svg = select<SVGSVGElement, unknown>(root);
  drawDefinitions(svg.append("defs"));
  const world = svg.append("g");
  const back = world.append("g").attr("aria-hidden", "true");
  const wireLayer = world.append("g").attr("aria-hidden", "true");
  const sparkLayer = world.append("g").attr("aria-hidden", "true");
  const actorLayer = world.append("g");
  const verbLayer = world.append("g").attr("aria-hidden", "true");

  let scene: Scene | null = null;
  let layout: Layout | null = null;
  let last: Frame | null = null;
  let size = { width: 0, height: 0 };
  let actors = new Map<string, Actor>();
  let wires: Wire[] = [];
  let lit: Lit[] = [];
  let actorNodes: Nodes<Actor> = actorLayer.selectAll("g.figure");
  let wireNodes: Nodes<Wire> = wireLayer.selectAll("g.wire");
  let hub = "";
  let verbs = "";
  let glide: Timer | null = null;
  let flow = 0;

  const zooming = zoom<SVGSVGElement, unknown>()
    .scaleExtent([0.5, 6])
    .on("zoom", ({ transform }: { transform: { toString: () => string } }) => {
      world.attr("transform", transform.toString());
      hands.point(null);
    });
  svg
    .call(zooming)
    .on("dblclick.zoom", null)
    .on("click", () => hands.pick(null));
  const dragging = drag<SVGGElement, Actor>()
    .clickDistance(4)
    .container(() => world.node() ?? root)
    .on("drag", ({ x, y }: Point, actor) => {
      Object.assign(actor, { x, y, dragged: true });
      hands.point(null);
      settle();
    });

  const nameWidth = (figure: Figure) =>
    scene && figure.id !== TASK
      ? measure(scene.words.name(figure), 11, 500)
      : 0;

  const show = (next: Scene) => {
    scene = next;
    const known = actors;
    actors = new Map(
      next.cast.figures.map((figure) => {
        const actor = known.get(figure.id) ?? newActor(figure);
        actor.figure = figure;
        return [figure.id, actor];
      }),
    );
    actorNodes = actorLayer
      .selectAll<SVGGElement, Actor>("g.figure")
      .data([...actors.values()], ({ figure }) => figure.id)
      .join((group) =>
        group
          .append("g")
          .attr("class", "figure")
          .attr("role", "button")
          .attr("tabindex", 0)
          .on("click", (event: Event, { figure }) => {
            event.stopPropagation();
            hands.pick({ id: figure.id });
          })
          .on("keydown", (event: KeyboardEvent, { figure }) => {
            if (event.key !== "Enter" && event.key !== " ") return;
            event.preventDefault();
            event.stopPropagation();
            hands.pick({ id: figure.id });
          })
          .on("pointermove", (event: PointerEvent, { figure }) =>
            pointAt(event, { id: figure.id }),
          )
          .on("pointerleave", () => hands.point(null))
          .call(dragging),
      );

    const waysOf = new Map(wires.map((wire) => [wire.link.id, wire]));
    wires = next.cast.links.map((link) => {
      const wire = waysOf.get(link.id) ?? { link, way: [], state: "" };
      wire.link = link;
      return wire;
    });
    wireNodes = wireLayer
      .selectAll<SVGGElement, Wire>("g.wire")
      .data(wires, ({ link }) => link.id)
      .join((group) => {
        const wire = group.append("g").attr("class", "wire");
        wire.append("path").attr("class", "glow");
        wire
          .append("path")
          .attr("class", "line")
          .attr("marker-end", ({ link }) => `url(#task-graph-${link.layer})`);
        wire
          .append("path")
          .attr("class", "hit")
          .on("click", (event: Event, { link }) => {
            event.stopPropagation();
            const latest = last && lastOn(link, last.at);
            if (latest) hands.pick({ event: latest });
          })
          .on("pointermove", (event: PointerEvent, { link }) => {
            const latest = last && lastOn(link, last.at);
            if (latest) pointAt(event, { event: latest });
          })
          .on("pointerleave", () => hands.point(null));
        return wire;
      });
    arrange(known.size > 0);
    if (last) frame(last);
  };
  const pointAt = (event: PointerEvent, on: Picked) => {
    // A finger hides what it points at, and picks it anyway.
    if (event.pointerType !== "touch")
      hands.point({ x: event.clientX, y: event.clientY, on });
  };

  /** Gives every figure its place; those that had another one glide there. */
  const arrange = (moving: boolean) => {
    if (!scene || size.width < 40 || size.height < 40) return;
    layout = layoutOf(scene.cast, size, nameWidth);
    const { width, height, places } = layout;
    svg.attr("viewBox", `0 0 ${width} ${height}`);
    zooming.translateExtent([
      [-width * 0.6, -height * 0.6],
      [width * 1.6, height * 1.6],
    ]);
    drawBack(back, layout, scene.words, measure);

    const starts = new Map<Actor, Point>();
    for (const actor of actors.values()) {
      const place = places.get(actor.figure.id);
      if (!place) continue;
      actor.place = place;
      actor.box = boxOf(actor.figure, height, nameWidth(actor.figure));
      actor.state = "";
      if (actor.dragged) continue;
      const far = Math.hypot(actor.x - place.x, actor.y - place.y) >= 1;
      // What was not there before has no way to go.
      if (moving && far && !calm.matches)
        starts.set(actor, { x: actor.x, y: actor.y });
      else Object.assign(actor, { x: place.x, y: place.y });
    }
    const { engineOf } = scene;
    actorNodes.each((actor, index, nodes) => {
      const element = nodes[index];
      const { figure, box } = actor;
      const outline = JSON.stringify([
        figure.members.length,
        box,
        engineOf(figure.id),
      ]);
      if (actor.outline === outline) return;
      actor.outline = outline;
      drawFigure(select(element), figure, box, engineOf(figure.id));
    });
    hub = "";
    glide?.stop();
    if (starts.size > 0)
      glide = timer((elapsed) => {
        const part = easeCubicOut(Math.min(1, elapsed / GLIDE_MS));
        for (const [actor, start] of starts) {
          if (actor.dragged) continue;
          actor.x = start.x + (actor.place.x - start.x) * part;
          actor.y = start.y + (actor.place.y - start.y) * part;
        }
        settle();
        if (part >= 1) glide?.stop();
      });
    settle();
  };

  const endOf = (id: string): End => {
    const actor = actors.get(id) ?? actors.get(TASK);
    const { x = 0, y = 0, box = { w: 0, h: 0 } } = actor ?? {};
    const part = actor ? partOf(actor.figure) : "crowd";
    return {
      x,
      y,
      ...box,
      hub: id === TASK,
      round: ROUND.has(part),
    };
  };
  /** Draws everything where it is now. */
  const settle = () => {
    if (!layout) return;
    actorNodes.attr(
      "transform",
      ({ x, y }) => `translate(${x.toFixed(1)},${y.toFixed(1)})`,
    );
    const middle = endOf(TASK);
    wireNodes.each((wire, index, nodes) => {
      const element = nodes[index];
      const { from, to, slot } = wire.link;
      wire.way = wayOf(slot, endOf(from), endOf(to), middle);
      const path = `M${wire.way
        .map(({ x, y }) => `${x.toFixed(1)} ${y.toFixed(1)}`)
        .join("L")}`;
      select(element).selectAll("path").attr("d", path);
    });
    verbs = "";
    if (last) drawVerbs(last);
  };

  const frame = (next: Frame) => {
    const before = last?.picked;
    last = next;
    if (!scene || !layout) return;
    const { story, words, cast } = scene;
    const { at, glow, shown, ghosts, wireTtlMs, picked } = next;
    const near = nearOf(next, cast, wires);
    svg.classed("has-pick", !!picked);

    actorNodes.each((actor, index, groups) => {
      const element = groups[index];
      const { figure } = actor;
      const layer = layerOf(figure.members[0]);
      const entered = figure.born <= at;
      actor.visible = (entered || ghosts) && (!layer || shown.has(layer));
      if (!actor.visible) {
        hide(element, actor);
        return;
      }
      const look = lookOf(figure, Math.max(at, figure.born), story);
      if (look.kind === "crowd") drawShare(element, look, actor.box);
      if (look.kind === "claim") drawLease(element, look, actor.box, at);
      if (look.kind === "task") {
        const { present, busy } = presentAt(story, at);
        const said = [
          words.state(figure, look, at),
          words.goal(look.goal),
        ] as const;
        const now = [...said, present, busy].join("|");
        if (hub !== now) drawHub(select(element), said, busy / present || 0);
        hub = now;
      }
      const member = figure.members[0];
      const times =
        member.kind === "run" && !figure.crowd
          ? member.interruptions
          : undefined;
      const interruption = times?.[bisectRight(times, at) - 1];
      const interrupted =
        shown.has("board") &&
        interruption !== undefined &&
        at - interruption <= glow;
      const isPicked = near.picked === figure.id;
      const classes = [
        "figure",
        partOf(figure),
        entered ? stateOf(look) : "ghost",
        entered && at - figure.born <= glow && figure.id !== TASK && "fresh",
        near.figures.has(figure.id) && "near",
        interrupted && "interrupted",
        isPicked && "picked",
      ]
        .filter(Boolean)
        .join(" ");
      const name = words.name(figure, look);
      const said = entered ? words.state(figure, look, at) : words.later;
      const note = entered ? words.note(figure, look, at) : "";
      const badge = entered ? badgeOf(look) : null;
      const number = numberOn(figure, look);
      const state = [classes, said, note, badge, number].join("|");
      if (actor.state === state) return;
      actor.state = state;
      element.removeAttribute("display");
      element.setAttribute("class", classes);
      element.setAttribute("aria-pressed", String(isPicked));
      element.setAttribute(
        "aria-label",
        [name, said, interrupted && words.interrupted]
          .filter(Boolean)
          .join(", "),
      );
      const group = select<SVGGElement, unknown>(element);
      group.select(".number").text(number);
      group
        .select(".badge")
        .attr("class", badge ? `badge is-${badge}` : "badge");
      group.select(".badge path").attr("d", badge ? badges[badge] : null);
      if (look.kind === "claim")
        group
          .select(".glyph")
          .attr(
            "d",
            look.moment.state === "held" ? glyphs.locked : glyphs.unlocked,
          );
      drawLabel(group, actor, name, note, measure);
    });

    lit = [];
    wireNodes.each((wire, index, nodes) => {
      const element = nodes[index];
      const { link } = wire;
      const latest = lastOn(link, at);
      const isNear = near.links.has(link.id);
      const isPicked = isNear && !!picked && "event" in picked;
      const visible =
        !!latest &&
        shown.has(link.layer) &&
        !!actors.get(link.from)?.visible &&
        !!actors.get(link.to)?.visible &&
        (isPicked || !isFaded(link, story, at, wireTtlMs));
      if (!visible) {
        hide(element, wire);
        return;
      }
      const age = at - latest.at;
      const heat = isPicked ? 1 : Math.max(0, 1 - age / glow);
      if (heat > 0)
        lit.push({
          wire,
          heat,
          events: link.events.filter(
            (event) => event.at <= at && at - event.at <= glow,
          ),
          picked: isPicked,
          dim: !!picked && !isNear,
        });
      const classes = [
        `wire layer-${link.layer}`,
        lasts(latest, story, at) && "lasting",
        heat > 0 && "lit",
        isNear && "near",
        isPicked && "picked",
      ]
        .filter(Boolean)
        .join(" ");
      const state = `${classes}|${heat.toFixed(2)}`;
      if (wire.state === state) return;
      wire.state = state;
      element.removeAttribute("display");
      element.setAttribute("class", classes);
      element.style.setProperty("--heat", heat.toFixed(2));
    });
    lit.sort(
      (left, right) =>
        Number(right.picked) - Number(left.picked) || right.heat - left.heat,
    );
    drawVerbs(next);
    drawSparks(next);
    if (picked && picked !== before) reveal(near.figures);
  };

  /** Moves the view only when what was picked is not in it. */
  const reveal = (figures: ReadonlySet<string>) => {
    if (!layout) return;
    const { width, height } = layout;
    const view = zoomTransform(root);
    const wanted = [...actors.values()].filter(({ figure }) =>
      figures.has(figure.id),
    );
    const seen = wanted.every(({ x, y }) => {
      const [left, top] = view.apply([x, y]);
      return left > 16 && top > 16 && left < width - 16 && top < height - 16;
    });
    if (!seen)
      svg
        .transition()
        .duration(calm.matches ? 0 : 240)
        .call(
          zooming.translateTo,
          mean(wanted, ({ x }) => x) ?? width / 2,
          mean(wanted, ({ y }) => y) ?? height / 2,
        );
  };

  /** Puts a word beside what happens right now, where nothing is in the way. */
  const drawVerbs = ({ at, picked }: Frame) => {
    if (!scene) return;
    const { words } = scene;
    const event = picked && "event" in picked ? picked.event : null;
    const now = [
      event?.id,
      ...lit.map(({ wire, events, dim }) =>
        [wire.link.id, events.length, dim].join(),
      ),
    ].join("|");
    if (verbs === now) return;
    verbs = now;
    const taken = [...actors.values()]
      .filter(({ visible }) => visible)
      .map(({ figure, place, box, x, y }) =>
        areaOf({ ...place, x, y }, box, nameWidth(figure)),
      );
    const spots: (Point & { id: string; layer: Layer; text: string })[] = [];
    for (const { wire, events, picked: isPicked, dim } of lit) {
      if (spots.length >= MOST_VERBS) break;
      const said = isPicked && event ? [event] : events;
      const latest = said.at(-1) ?? lastOn(wire.link, at);
      if (dim || !latest || wire.way.length === 0) continue;
      const verb = words.verb(latest);
      const same = said.filter((each) => words.verb(each) === verb).length;
      const text = same > 1 ? words.times(verb, same) : verb;
      const half = measure(text, 11, 500) / 2 + 4;
      const around = ({ x, y }: Point): Area => ({
        x0: x - half,
        x1: x + half,
        y0: y - 9,
        y1: y + 7,
      });
      const places = VERB_SPOTS.map((part) => wire.way[Math.round(part * WAY)]);
      const free = places.find(
        (place) => !taken.some((area) => meet(area, around(place))),
      );
      const spot = free ?? (isPicked ? places[0] : undefined);
      if (!spot) continue;
      taken.push(around(spot));
      spots.push({ ...spot, id: wire.link.id, layer: wire.link.layer, text });
    }
    verbLayer
      .selectAll<SVGTextElement, (typeof spots)[number]>("text")
      .data(spots, ({ id }) => id)
      .join("text")
      .attr("class", "verb")
      .attr("x", ({ x }) => x)
      .attr("y", ({ y }) => y + 4)
      .text(({ text }) => text);
  };

  /** Sparks that run along what happens, from who did it to what it reached. */
  const drawSparks = ({ moving }: Frame) => {
    const running = calm.matches
      ? []
      : lit.filter((each) => moving || each.picked);
    sparkLayer
      .selectAll<SVGGElement, Lit>("g")
      .data(running, ({ wire }) => wire.link.id)
      .join((group) => {
        const sparks = group
          .append("g")
          .attr("class", ({ wire }) => `layer-${wire.link.layer}`);
        for (let index = 0; index < SPARKS; index += 1)
          sparks
            .append("rect")
            .attr("class", "spark")
            .attr("width", SPARK)
            .attr("height", SPARK)
            .attr("rx", 1);
        return sparks;
      });
    if (running.length === 0) {
      cancelAnimationFrame(flow);
      flow = 0;
    } else if (flow === 0) flow = requestAnimationFrame(runSparks);
  };
  const runSparks = (now: number) => {
    sparkLayer
      .selectAll<SVGGElement, Lit>("g")
      .each(({ wire: { way }, heat, dim }, index, nodes) => {
        const element = nodes[index];
        if (way.length < 2) return;
        const strength = dim ? 0.18 : 0.35 + 0.65 * heat;
        [...element.children].forEach((spark, index) => {
          const part = (now / SPARK_MS + index / SPARKS) % 1;
          const step = part * (way.length - 1);
          const from = Math.min(way.length - 2, Math.floor(step));
          const [a, z] = [way[from], way[from + 1]];
          const rest = step - from;
          const middle = {
            x: a.x + (z.x - a.x) * rest,
            y: a.y + (z.y - a.y) * rest,
          };
          spark.setAttribute("x", (middle.x - SPARK / 2).toFixed(1));
          spark.setAttribute("y", (middle.y - SPARK / 2).toFixed(1));
          spark.setAttribute(
            "opacity",
            (Math.sin(part * Math.PI) * strength).toFixed(2),
          );
        });
      });
    flow = requestAnimationFrame(runSparks);
  };

  return {
    show,
    frame,
    resize: (next) => {
      if (next.width === size.width && next.height === size.height) return;
      size = next;
      arrange(false);
      if (last) frame(last);
    },
    zoomBy: (factor) => {
      svg
        .transition()
        .duration(calm.matches ? 0 : 180)
        .call(zooming.scaleBy, factor);
    },
    fit: () => {
      for (const actor of actors.values()) actor.dragged = false;
      arrange(true);
      if (last) frame(last);
      svg
        .transition()
        .duration(calm.matches ? 0 : 220)
        .call(zooming.transform, zoomIdentity);
    },
    destroy: () => {
      glide?.stop();
      cancelAnimationFrame(flow);
      svg.interrupt().on(".zoom", null).on("click", null);
      svg.selectAll("*").remove();
    },
  };
};

const newActor = (figure: Figure): Actor => ({
  figure,
  place: { x: 0, y: 0, side: "below", room: 0 },
  box: { w: 0, h: 0 },
  x: NaN,
  y: NaN,
  dragged: false,
  outline: "",
  state: "",
  visible: false,
});

/** What belongs to the thing that was picked; everything else steps back. */
type Near = {
  /** The figure that was picked, or that holds what was picked. */
  picked: string | null;
  figures: ReadonlySet<string>;
  links: ReadonlySet<string>;
};
const nearOf = (
  { at, shown, picked }: Frame,
  { figureOf }: Cast,
  wires: readonly Wire[],
): Near => {
  const figures = new Set<string>();
  const links = new Set<string>();
  let figure: string | null = null;
  if (picked && "event" in picked) {
    const { event } = picked;
    const from = figureOf.get(event.from)?.id ?? TASK;
    const to = figureOf.get(event.to)?.id ?? TASK;
    figures.add(from).add(to);
    links.add(`${from}|${to}|${event.layer}`);
  } else if (picked) {
    figure = figureOf.get(picked.id)?.id ?? picked.id;
    figures.add(figure);
    for (const { link } of wires)
      if (
        (link.from === figure || link.to === figure) &&
        link.times[0] <= at &&
        shown.has(link.layer)
      ) {
        links.add(link.id);
        figures.add(link.from).add(link.to);
      }
  }
  return { picked: figure, figures, links };
};

/** Whether what happened last on a link is still true. */
const lasts = (event: StoryEvent, story: Story, at: number): boolean => {
  if (event.verb === "peer_wait")
    return event.until === null || at < event.until;
  if (event.verb === "claimed") return at < event.grant.until;
  if (event.verb !== "asked" && event.verb !== "needs_consent") return false;
  const node = story.node.get(event.to);
  return (
    (node?.kind === "question" || node?.kind === "consent") &&
    (node.settled === null || at < node.settled)
  );
};

const hide = (element: SVGGElement, drawn: { state: string }): void => {
  if (drawn.state === "hidden") return;
  drawn.state = "hidden";
  element.setAttribute("display", "none");
};
