import type { Selection } from "d3";
import { LEASE_MS } from "../claims-model";
import type { RunEngine } from "../context";
import type { Figure } from "./cast";
import { HUB_CORNER, type Box, type Layout, type Place } from "./layout";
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

export const drawDefinitions = (
  defs: Selection<SVGDefsElement, unknown, null, undefined>,
): void => {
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
};

/** The Agents whose Runs have no room for names. */
export const drawBack = (
  back: One,
  { sectors }: Layout,
  words: Words,
  measure: Measure,
): void => {
  back
    .selectAll("text")
    .data(sectors)
    .join("text")
    .attr("class", "sector")
    .attr("x", ({ at }) => at.x)
    .attr("y", ({ at, side }) => at.y + (side === "above" ? 0 : 8))
    .text(({ agent, room }) =>
      cut(words.agentOf(agent), room, 11, 400, measure),
    );
};

/** What a figure is, in the words of the stylesheet. */
export const partOf = ({ crowd, members: [node] }: Figure): string => {
  if (crowd) return crowd.of === "artifact" ? "artifact-stack" : "crowd";
  if (node.kind !== "run") return node.kind;
  switch (node.run.role_kind) {
    case "participant":
      return "run";
    case "goal_judge":
      return "judge";
    case "dreaming":
      return "dreaming";
  }
};

/** Where the pages of a stack lie: two behind, and the one in front. */
const SHEETS = ["translate(-2,-2)", "translate(1.5,-0.5)"];
const FRONT = "translate(5,1)";

export const drawFigure = (
  group: One,
  figure: Figure,
  box: Box,
  engine: RunEngine | null,
): void => {
  group.selectAll("*").remove();
  const add = (name: string, className: string) =>
    group.append(name).attr("class", className);
  /** A square around the middle. */
  const square = (className: string, size: number, corner: number) =>
    add("rect", className)
      .attr("x", -size / 2)
      .attr("y", -size / 2)
      .attr("width", size)
      .attr("height", size)
      .attr("rx", corner);
  const part = partOf(figure);
  const [node] = figure.members;

  if (node.kind === "run" && !figure.crowd) {
    square("halo", 42, 11);
    square("ping", 30, 6);
    add("path", "interruption")
      .attr("d", glyphs.interruption)
      .attr("transform", "translate(-15,-14) scale(1.4)");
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
      square("shape", box.w, HUB_CORNER);
      add("path", "gauge-track").attr("d", frame);
      // Its length counts as 1, so that a dash is a share of the way around.
      add("path", "gauge").attr("d", frame).attr("pathLength", 1);
      add("text", "status");
      add("text", "goal").attr("y", 14);
      break;
    case "person":
      square("shape", 32, 9);
      add("path", "glyph solid").attr("d", glyphs.person);
      break;
    case "run":
    case "judge": {
      if (part === "judge") add("path", "shape").attr("d", shapes.shield);
      else square("shape", 28, 5);
      const sign = signOf(engine);
      if (sign.kind === "logo")
        add("path", "glyph solid")
          .attr("transform", "translate(-7,-7) scale(0.583)")
          .attr("d", sign.path);
      else add("path", "glyph").attr("d", glyphs.robot);
      break;
    }
    case "dreaming":
      square("shape", 28, 5);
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
    case "artifact-stack": {
      for (const sheet of SHEETS)
        add("path", "shape sheet")
          .attr("d", shapes.page)
          .attr("transform", sheet);
      add("path", "shape").attr("d", shapes.page).attr("transform", FRONT);
      add("path", "glyph").attr("d", shapes.fold).attr("transform", FRONT);
      // In the middle of the page in front.
      add("text", "number").attr("x", 5).attr("y", 8);
      break;
    }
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
    .attr("rx", part === "task" ? HUB_CORNER + 5 : 10);
  const badge = add("g", "badge").attr(
    "transform",
    part === "task"
      ? `translate(${box.w / 2 - 3},${3 - box.h / 2}) scale(1.6)`
      : part === "artifact"
        ? "translate(10,-12)"
        : "translate(12,-12)",
  );
  badge
    .append("rect")
    .attr("x", -7)
    .attr("y", -7)
    .attr("width", 14)
    .attr("height", 14)
    .attr("rx", 3.5);
  badge.append("path");
  add("text", "name");
  add("text", "note");
};

// What changes from moment to moment ---------------------------------------

/** The number inside a figure. */
export const numberOn = (
  { crowd, members: [node] }: Figure,
  look: Look,
): string => {
  if (look.kind === "crowd")
    return crowd?.of === "artifact" ? `×${look.entered}` : String(look.entered);
  if (look.kind === "artifact") return String(look.version);
  if (node.kind === "candidate") return String(node.number);
  return node.kind === "question" ? "?" : "";
};

export const drawLabel = (
  group: One,
  { figure, box, place }: Drawn,
  name: string,
  note: string,
  measure: Measure,
): void => {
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
};

const CROWD_CORNER = 9;
/** A bar at the bottom of a cluster, as long as `part` of its width. */
const share = ({ w, h }: Box, part: number): string => {
  const room = w - 18;
  return `M${-room / 2} ${h / 2 - 9}h${(room * part).toFixed(1)}`;
};
/** How much of a cluster is busy. */
export const drawShare = (
  element: SVGGElement,
  { entered, busy }: Extract<Look, { kind: "crowd" }>,
  box: Box,
): void => {
  element
    .querySelector(".share")
    ?.setAttribute("d", busy > 0 ? share(box, busy / entered) : "");
};

/** How much of the lease is left unless progress renews it. */
export const drawLease = (
  element: SVGGElement,
  { moment }: Extract<Look, { kind: "claim" }>,
  box: Box,
  at: number,
): void => {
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
};

/** The way around the Task, clockwise from the middle of its upper side. */
const frame = (() => {
  const half = 42.5;
  const corner = HUB_CORNER + 4.5;
  const side = half - corner;
  const turn = (x: number, y: number) =>
    `a${corner} ${corner} 0 0 1 ${x * corner} ${y * corner}`;
  return `M0 ${-half}h${side}${turn(1, 1)}v${2 * side}${turn(-1, 1)}h${-2 * side}${turn(-1, -1)}v${-2 * side}${turn(1, -1)}Z`;
})();
/** The Task itself: its state, and which share of its Runs is at work. */
export const drawHub = (
  group: One,
  [status, goal]: readonly [status: string, goal: string],
  busy: number,
): void => {
  group
    .select(".status")
    .attr("y", goal ? 0 : 4.5)
    .text(status);
  group.select(".goal").text(goal);
  group
    .select(".gauge")
    .attr("stroke-dasharray", `${busy} 1`)
    .attr("display", busy > 0 ? null : "none");
};

// Room for words -----------------------------------------------------------

type Measure = (text: string, size: number, weight: number) => number;
export const measurer = (root: SVGSVGElement): Measure => {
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
};
const cut = (
  text: string,
  room: number,
  size: number,
  weight: number,
  measure: Measure,
): string => {
  if (measure(text, size, weight) <= room) return text;
  const letters = [...text];
  while (letters.length > 1) {
    letters.pop();
    const shorter = `${letters.join("").trimEnd()}…`;
    if (measure(shorter, size, weight) <= room) return shorter;
  }
  return "…";
};
