import { arc, type Selection } from "d3";
import { LEASE_MS } from "../claims-model";
import type { RunEngine } from "../context";
import type { Figure } from "./cast";
import { type Box, type Layout, type Place } from "./layout";
import type { Look } from "./look";
import { arrows, glyphs, shapes, signOf } from "./marks";
import { layers, TASK } from "./story";
import type { Words } from "./words";

type One = Selection<SVGGElement, unknown, null, undefined>;
/** The distance between the two lines below a figure. */
const LINE = 12;
/** A figure and the room it has. */
type Drawn = { figure: Figure; place: Place; box: Box };

// What is drawn once -------------------------------------------------------

export function drawDefinitions(
  defs: Selection<SVGDefsElement, unknown, null, undefined>,
): void {
  const glow = defs.append("radialGradient").attr("id", "task-graph-glow");
  for (const [offset, opacity] of [
    [0.3, 0.55],
    [0.62, 0.16],
    [1, 0],
  ])
    glow
      .append("stop")
      .attr("class", "glow-stop")
      .attr("offset", offset)
      .attr("stop-opacity", opacity);
  for (const layer of layers)
    defs
      .append("marker")
      .attr("id", `task-graph-${layer}`)
      .attr("viewBox", "-12 -6 14 12")
      .attr("markerWidth", 14)
      .attr("markerHeight", 12)
      .attr("markerUnits", "userSpaceOnUse")
      .attr("orient", "auto")
      .append("path")
      .attr("class", `arrow layer-${layer}${arrows[layer].open ? " open" : ""}`)
      .attr("d", arrows[layer].path);
}

/** The Agents whose Runs have no room for names. */
export function drawBack(back: One, { sectors }: Layout, words: Words): void {
  back
    .selectAll("text")
    .data(sectors)
    .join("text")
    .attr("class", "sector")
    .attr("x", ({ at }) => at.x)
    .attr("y", ({ at, side }) => at.y + (side === "above" ? 0 : 8))
    .text(({ agent }) => words.agentOf(agent));
}

/** What a single figure is, in the words of the stylesheet. */
export function partOf({ members: [node] }: Figure): string {
  if (node.kind !== "run") return node.kind;
  switch (node.run.role_kind) {
    case "participant":
      return "run";
    case "goal_judge":
      return "judge";
    case "dreaming":
      return "dreaming";
  }
}

export function drawFigure(
  group: One,
  figure: Figure,
  box: Box,
  engine: RunEngine | null,
): void {
  group.selectAll("*").remove();
  const add = (name: string, className: string) =>
    group.append(name).attr("class", className);
  const part = figure.crowd ? "crowd" : partOf(figure);
  const [node] = figure.members;

  if (node.kind === "run" && !figure.crowd) {
    add("circle", "halo").attr("r", 38);
    add("circle", "ping").attr("r", 16);
  }
  switch (part) {
    case "crowd": {
      // One calm surface with a number. A mark for each member would make a
      // dense pattern of holes, which many people cannot bear to look at.
      add("rect", "shape")
        .attr("x", -box.w / 2)
        .attr("y", -box.h / 2)
        .attr("width", box.w)
        .attr("height", box.h)
        .attr("rx", CROWD_CORNER);
      // Only what Runs and claims do has a share that says something.
      if (node.kind === "run" || node.kind === "claim") {
        add("text", "number").attr("y", 3);
        add("path", "share-track").attr("d", share(box, 1));
        add("path", "share");
      } else add("text", "number").attr("y", 5.5);
      break;
    }
    case "task":
      add("circle", "shape").attr("r", 38);
      add("path", "gauge-track").attr("d", ring(1));
      add("path", "gauge");
      add("text", "status");
      add("text", "goal").attr("y", 14);
      break;
    case "person":
      add("rect", "shape")
        .attr("x", -16)
        .attr("y", -16)
        .attr("width", 32)
        .attr("height", 32)
        .attr("rx", 9);
      add("path", "glyph solid").attr("d", glyphs.person);
      break;
    case "run":
    case "judge": {
      if (part === "judge") add("path", "shape").attr("d", shapes.shield);
      else add("circle", "shape").attr("r", 15);
      const sign = signOf(engine);
      if (sign.kind === "logo")
        add("path", "glyph solid")
          .attr("transform", "translate(-7,-7) scale(0.583)")
          .attr("d", sign.path);
      else if (sign.kind === "letter")
        add("text", "letter").attr("y", 4.5).text(sign.letter);
      else add("path", "glyph").attr("d", glyphs.chip);
      break;
    }
    case "dreaming":
      add("circle", "shape").attr("r", 15);
      add("path", "glyph solid").attr("d", glyphs.moon);
      break;
    case "claim":
      add("rect", "shape")
        .attr("x", -box.w / 2)
        .attr("y", -box.h / 2)
        .attr("width", box.w)
        .attr("height", box.h)
        .attr("rx", box.h / 2);
      add("path", "glyph").attr(
        "transform",
        `translate(${-box.w / 2 + 12},-1.5)`,
      );
      add("path", "lease");
      break;
    case "artifact":
      add("path", "shape").attr("d", shapes.page);
      add("path", "glyph").attr("d", shapes.fold);
      add("text", "number").attr("y", 7);
      break;
    case "candidate":
      add("path", "shape").attr("d", shapes.hexagon);
      add("text", "number").attr("y", 4.5);
      break;
    case "question":
      add("path", "shape").attr("d", shapes.bubble);
      add("text", "number").attr("y", 2.5);
      break;
    case "consent":
      add("path", "shape").attr("d", shapes.diamond);
      add("path", "glyph").attr("d", glyphs.outward);
      break;
  }
  add("rect", "reticle")
    .attr("x", -box.w / 2 - 5)
    .attr("y", -box.h / 2 - 5)
    .attr("width", box.w + 10)
    .attr("height", box.h + 10)
    .attr("rx", part === "task" ? box.w / 2 + 5 : 10);
  const badge = add("g", "badge").attr(
    "transform",
    part === "artifact" ? "translate(10,-12)" : "translate(12,-12)",
  );
  badge.append("circle").attr("r", 7);
  badge.append("path");
  add("text", "name");
  add("text", "note");
}

// What changes from moment to moment ---------------------------------------

/** The number inside a figure. */
export function numberOn({ members: [node] }: Figure, look: Look): string {
  if (look.kind === "crowd") return String(look.entered);
  if (look.kind === "artifact") return String(look.version);
  if (node.kind === "candidate") return String(node.number);
  return node.kind === "question" ? "?" : "";
}

export function drawLabel(
  group: One,
  { figure, box, place }: Drawn,
  name: string,
  note: string,
  measure: Measure,
): void {
  if (figure.id === TASK) return;
  if (figure.members[0].kind === "claim" && !figure.crowd) {
    group
      .select(".name")
      .attr("x", -box.w / 2 + 22)
      .attr("y", 4)
      .attr("text-anchor", "start")
      .text(cut(name, box.w - 30, 11, 500, measure));
    return;
  }
  const beside = place.side === "right";
  const x = beside ? box.w / 2 + 6 : 0;
  const y = beside
    ? note
      ? -2
      : 4
    : place.side === "above"
      ? -box.h / 2 - 7 - (note ? LINE : 0)
      : box.h / 2 + 14;
  const write = (part: string, top: number, text: string) =>
    group
      .select(part)
      .attr("x", x)
      .attr("y", top)
      .attr("text-anchor", beside ? "start" : "middle")
      .text(place.room > 0 ? text : "");
  write(".name", y, cut(name, place.room, 11, 500, measure));
  write(
    ".note",
    y + LINE,
    cut(note, Math.max(place.room, 84), 10, 400, measure),
  );
}

const CROWD_CORNER = 9;
/** A bar at the bottom of a cluster, as long as `part` of its width. */
function share({ w, h }: Box, part: number): string {
  const room = w - 18;
  return `M${-room / 2} ${h / 2 - 9}h${(room * part).toFixed(1)}`;
}
/** How much of a cluster is busy. */
export function drawShare(
  element: SVGGElement,
  { entered, busy }: Extract<Look, { kind: "crowd" }>,
  box: Box,
): void {
  element
    .querySelector(".share")
    ?.setAttribute("d", busy > 0 ? share(box, busy / entered) : "");
}

/** How much of the lease is left unless progress renews it. */
export function drawLease(
  element: SVGGElement,
  { moment }: Extract<Look, { kind: "claim" }>,
  box: Box,
  at: number,
): void {
  const left =
    moment.state === "held"
      ? Math.min(1, (moment.grant.until - at) / LEASE_MS)
      : 0;
  const x = -box.w / 2 + 10;
  element
    .querySelector(".lease")
    ?.setAttribute(
      "d",
      left > 0 ? `M${x} ${box.h / 2}h${((box.w - 20) * left).toFixed(1)}` : "",
    );
}

const gauge = arc<number>()
  .innerRadius(41)
  .outerRadius(43.5)
  .startAngle(0)
  .endAngle((part) => 2 * Math.PI * part)
  .cornerRadius(1.25);
const ring = (part: number) => gauge(part);
/** The Task itself: its state, and how many of its Runs work right now. */
export function drawHub(
  group: One,
  [status, goal]: readonly [status: string, goal: string],
  busy: number,
): void {
  group
    .select(".status")
    .attr("y", goal ? 0 : 4.5)
    .text(status);
  group.select(".goal").text(goal);
  group.select(".gauge").attr("d", busy > 0 ? ring(busy) : null);
}

// Room for words -----------------------------------------------------------

type Measure = (text: string, size: number, weight: number) => number;
export function measurer(root: SVGSVGElement): Measure {
  const pen = document.createElement("canvas").getContext("2d");
  const family = getComputedStyle(root).fontFamily;
  const known = new Map<string, number>();
  return (text, size, weight) => {
    const key = `${weight} ${size} ${text}`;
    let width = known.get(key);
    if (width === undefined) {
      if (pen) pen.font = `${weight} ${size}px ${family}`;
      width = pen?.measureText(text).width ?? text.length * size * 0.6;
      known.set(key, width);
    }
    return width;
  };
}
function cut(
  text: string,
  room: number,
  size: number,
  weight: number,
  measure: Measure,
): string {
  if (measure(text, size, weight) <= room) return text;
  const letters = [...text];
  while (letters.length > 1) {
    letters.pop();
    const shorter = `${letters.join("").trimEnd()}…`;
    if (measure(shorter, size, weight) <= room) return shorter;
  }
  return "…";
}
