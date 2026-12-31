import assert from "node:assert/strict";
import { test } from "node:test";
import { axisOf, quietUntil, stretchesOf } from "../../src/tasks/graph/axis.ts";
import {
  artifactGroupOf,
  ARTIFACTS_KEPT,
  castOf,
  CROWD,
  lastOn,
  RUNS_APART,
} from "../../src/tasks/graph/cast.ts";
import { isFaded, overSince } from "../../src/tasks/graph/fading.ts";
import {
  areaOf,
  boxOf,
  layoutOf,
  meet,
  wayOf,
} from "../../src/tasks/graph/layout.ts";
import {
  barsOf,
  densityOf,
  rowsOf,
  ticksOf,
  toolSpansOf,
  workOf,
} from "../../src/tasks/graph/lanes.ts";
import {
  fittingSpeed,
  momentOf,
  opening,
  playbackAfter,
  speeds,
} from "../../src/tasks/graph/playback.ts";
import {
  badgeOf,
  lookOf,
  stateOf,
  toneOf,
} from "../../src/tasks/graph/look.ts";
import { badges } from "../../src/tasks/graph/marks.ts";
import { newestArtifacts } from "../../src/tasks/graph/moment.ts";
import { TASK, tell } from "../../src/tasks/graph/story.ts";
import { addRuns, busyTask } from "../../tests/busy-task.ts";
import { crowdedTask } from "../../tests/crowded-task.ts";
import {
  artifact,
  claim,
  minutes,
  run,
  uuid,
} from "../../tests/workspace-data.ts";
import { newWorld } from "../../tests/workspace-server.ts";

const storyOf = (shelf) => tell({ ...shelf, task: shelf.tasks[0] });
const busy = storyOf(busyTask(newWorld()));
const crowded = storyOf(crowdedTask(newWorld()));
/** What takes part in the most ways at once: a full Task with more claims. */
const mixed = (() => {
  const shelf = crowdedTask(newWorld(), 1000);
  for (const [index, resource_kind] of ["chapter", "table"].entries())
    shelf.claims.push(claim({ id: uuid(210 + index), resource_kind }));
  return storyOf(shelf);
})();

/** Many Runs of one Agent, alone or with all that they made and hold. */
const withRuns = (count, more = 0) => {
  const shelf = busyTask(newWorld());
  addRuns(shelf, count);
  for (let index = 0; index < more; index += 1) {
    shelf.claims.push(
      claim({ id: uuid(700 + index), resource_key: `page-${index}` }),
    );
    shelf.artifacts.push(
      artifact({ id: uuid(800 + index), name: `page-${index}.md` }),
    );
  }
  return storyOf(shelf);
};

const crowdsOf = ({ figures }) =>
  figures.flatMap(({ crowd, members }) =>
    crowd ? [[crowd.of, members.length]] : [],
  );

test("a small Task is drawn as it is", () => {
  const { figures, links, figureOf } = castOf(busy);
  assert.ok(busy.nodes.length <= CROWD);
  assert.deepEqual(
    figures.map(({ id }) => id),
    busy.nodes.map(({ id }) => id),
  );
  assert.deepEqual(crowdsOf({ figures }), []);
  for (const { from, to } of links) {
    assert.notEqual(from, to);
    assert.ok(figureOf.has(from) && figureOf.has(to));
  }
});

test("alike nodes of a big Task become clusters that keep each of them", () => {
  assert.ok(crowded.nodes.length > 300);
  const { figures, figureOf } = castOf(crowded);
  assert.ok(figures.length <= CROWD, String(figures.length));
  // Everything that takes part is still in the picture, exactly once.
  const members = figures.flatMap((figure) => figure.members);
  assert.equal(members.length, crowded.nodes.length);
  assert.equal(new Set(members).size, members.length);
  for (const node of crowded.nodes)
    assert.ok(figureOf.get(node.id).members.includes(node));

  const crowds = crowdsOf({ figures });
  const count = (kind) => crowds.filter(([of]) => of === kind).length;
  // One for each Agent, and one for each kind of thing that they claim.
  assert.equal(count("run"), 4);
  assert.equal(count("claim"), 2);
  assert.equal(count("artifact"), 1);
  // What the newest submission is about stays by itself.
  assert.equal(figureOf.get(uuid(500)).crowd, null);
  assert.equal(figureOf.get(TASK).crowd, null);
});

test("dozens of Runs each stand on their own", () => {
  const crowdedRuns = (count, more) =>
    crowdsOf(castOf(withRuns(count, more))).filter(([of]) => of === "run");
  for (const count of [12, 16, 48, RUNS_APART]) {
    assert.deepEqual(crowdedRuns(count), [], String(count));
    // What else there is may gather, but not the Runs.
    assert.deepEqual(crowdedRuns(count, 30), [], String(count));
  }
  // The third Run belongs to another Agent and stays on its own.
  assert.deepEqual(crowdedRuns(RUNS_APART + 1), [["run", RUNS_APART]]);
});

test("claims of many kinds share one cluster, so that there is room", () => {
  const claims = castOf(mixed).figures.filter(
    ({ members: [node] }) => node.kind === "claim",
  );
  assert.equal(claims.length, 1);
  assert.deepEqual(claims[0].crowd, { of: "claim", resource: null });
});

/** A Task of so many Runs with Artifacts of these names, the oldest first. */
const withArtifacts = (runs, names) => {
  const shelf = busyTask(newWorld());
  const [task] = shelf.tasks;
  task.runs = task.runs.slice(0, runs);
  addRuns(shelf, runs);
  shelf.artifacts = names.map((name, index) =>
    artifact({
      id: uuid(800 + index),
      name,
      created_at: minutes(-45 + index),
    }),
  );
  shelf.candidates = [];
  shelf.judgments = [];
  return shelf;
};
const stacksOf = (story) =>
  castOf(story).figures.flatMap(({ id, crowd, members }) =>
    crowd?.of === "artifact" ? [[id, members.map(({ name }) => name)]] : [],
  );
const numbered = (count, name) =>
  Array.from({ length: count }, (_, index) => name(index));

test("the end of its name tells the kind of an Artifact", () => {
  for (const [name, group] of [
    ["dist/Bundle.TAR.GZ", "package"],
    ["tool-1.0-py3-none-any.whl", "package"],
    ["README.md", "doc"],
    ["report.html", "doc"],
    ["src/main.rs", "code"],
    ["view.tsx", "code"],
    ["ledger.jsonl", "data"],
    ["config.yml", "data"],
    ["cover.png", "other"],
    ["book-skills", "other"],
  ])
    assert.equal(artifactGroupOf({ name }), group, name);
});

test("Artifacts beyond the first eight stand on a stack of their kind", () => {
  const kept = numbered(ARTIFACTS_KEPT, (index) => `page-${index}.md`);
  // The newest ones stay by themselves, so the older ones come first here.
  const stacks = (...older) =>
    stacksOf(storyOf(withArtifacts(3, [...older, ...kept])));
  assert.deepEqual(stacks(), []);
  assert.deepEqual(stacks("a.json", "b.py", "c.zip"), []);
  assert.deepEqual(stacks("a.json", "b.json", "c.zip", "d.zip", "e.py"), [
    ["crowd:artifact:data", ["b.json", "a.json"]],
    ["crowd:artifact:package", ["d.zip", "c.zip"]],
  ]);
  // With too many kinds, those with one Artifact share the last stack.
  const many = stacks("a.json", "b.json", "c.zip", "d.py", "e.txt");
  assert.deepEqual(many, [
    ["crowd:artifact:data", ["b.json", "a.json"]],
    ["crowd:artifact:other", ["e.txt", "d.py", "c.zip"]],
  ]);
});

test("what was delivered stays by itself, however old it is", () => {
  const shelf = withArtifacts(
    3,
    numbered(20, (index) => `part-${index}.json`),
  );
  const { candidates } = busyTask(newWorld());
  shelf.candidates = [
    {
      ...candidates[0],
      artifact_versions: [{ artifact_id: uuid(800), version: 1 }],
    },
    ...candidates.slice(1).map((each) => ({ ...each, artifact_versions: [] })),
  ];
  const alone = () =>
    castOf(storyOf(shelf)).figureOf.get(uuid(800)).crowd === null;
  assert.equal(alone(), false);
  shelf.tasks[0].deliverable_candidate_id = candidates[0].id;
  assert.equal(alone(), true);
});

test("a stack knows what had entered, the last update first", () => {
  const shelf = withArtifacts(
    3,
    numbered(12, (index) => `part-${index}.json`),
  );
  // The oldest one got another version after all the others of the stack.
  shelf.artifacts.unshift({
    ...shelf.artifacts[0],
    version: 2,
    created_at: minutes(-10),
  });
  const story = storyOf(shelf);
  const [figure] = castOf(story).figures.filter(({ crowd }) => crowd);
  assert.equal(figure.members.length, 4);
  const at = (offset) => Date.parse(minutes(offset));
  const names = (offset) =>
    newestArtifacts(figure.members, at(offset)).map(({ name }) => name);
  assert.deepEqual(names(-44), ["part-1.json", "part-0.json"]);
  assert.equal(lookOf(figure, at(-44), story).entered, 2);
  assert.deepEqual(names(0), [
    "part-0.json",
    "part-3.json",
    "part-2.json",
    "part-1.json",
  ]);
});

test("a Run between turns looks present, and one that left looks gone", () => {
  const shelf = busyTask(newWorld());
  shelf.tasks[0].runs = [
    run({ id: uuid(901) }),
    run({ id: uuid(902), phase: "retired" }),
  ];
  shelf.activities = [];
  const story = storyOf(shelf);
  const looks = [uuid(901), uuid(902)].map((id) =>
    lookOf({ members: [story.node.get(id)] }, story.until, story),
  );
  assert.deepEqual(looks.map(stateOf), ["between", "ended"]);
  assert.deepEqual(looks.map(toneOf), ["brand", "neutral"]);
  assert.deepEqual(looks.map(badgeOf), [null, "exit"]);
  const badgeAfter = (phase) =>
    badgeOf({ kind: "run", moment: { state: "ended", phase } });
  assert.deepEqual(
    ["retired", "stopped", "completed", "failed"].map(badgeAfter),
    ["exit", "exit", "check", "cross"],
  );
  assert.equal(new Set(Object.values(badges)).size, Object.keys(badges).length);
});

test("a link knows the last thing that passed along it", () => {
  const { links } = castOf(crowded);
  const link = links.find(({ events }) => events.length > 5);
  const [first, second] = link.events;
  assert.equal(lastOn(link, first.at - 1), undefined);
  assert.equal(lastOn(link, first.at)?.at, first.at);
  assert.equal(lastOn(link, second.at - 0.5)?.id, first.id);
  assert.equal(lastOn(link, Infinity), link.events.at(-1));
});

const NOON = Date.parse("2026-01-01T12:00:00Z");
/** A link and a story of nothing but what a test gives them. */
const linkOf = (...events) => ({
  events: events.map(([offset, verb, rest]) => ({
    at: NOON + offset * MINUTE,
    verb,
    ...rest,
  })),
});
const about = (...nodes) => ({
  closed: null,
  node: new Map(nodes.map((node) => [node.id, node])),
});
const overAt = (link, story, offset) => {
  const since = overSince(link, story, NOON + offset * MINUTE);
  return since === null ? null : (since - NOON) / MINUTE;
};
const until = (offset) => ({ grant: { until: NOON + offset * MINUTE } });

test("a line of claims is over when the last of them is let go", () => {
  const link = linkOf(
    [0, "claimed", until(5)],
    [1, "claimed", until(3)],
    [3, "released", until(3)],
    [5, "lapsed", until(5)],
    [9, "claimed", until(12)],
  );
  assert.equal(overAt(link, about(), -1), null);
  assert.equal(overAt(link, about(), 4), null);
  assert.equal(overAt(link, about(), 5), 5);
  assert.equal(overAt(link, about(), 8), 5);
  assert.equal(overAt(link, about(), 9), null);
  assert.equal(overAt(link, about(), 12), 12);
});

test("a line lasts as long as a Run, a question or a judgment goes on", () => {
  const at = (offset) => offset && NOON + offset * MINUTE;
  const story = about(
    { id: "gone", kind: "run", ended: at(4) },
    { id: "here", kind: "run", ended: null },
    { id: "ask", kind: "question", settled: at(6) },
    { id: "open", kind: "consent", settled: null },
  );
  const joined = [0, "joined", { to: "gone" }];
  assert.equal(overAt(linkOf(joined), story, 3), null);
  assert.equal(overAt(linkOf(joined), story, 7), 4);
  // One of a cluster is enough.
  const both = linkOf(joined, [1, "joined", { to: "here" }]);
  assert.equal(overAt(both, story, 7), null);
  assert.equal(overAt(linkOf([4, "left", { from: "gone" }]), story, 7), 4);
  const asked = linkOf([1, "asked", { to: "ask" }]);
  assert.equal(overAt(asked, story, 5), null);
  assert.equal(overAt(asked, story, 7), 6);
  const consent = linkOf([1, "needs_consent", { to: "open" }]);
  assert.equal(overAt(consent, story, 99), null);
  const judging = (settled_at) =>
    linkOf([1, "judging", { judgment: { settled_at } }]);
  assert.equal(overAt(judging(null), story, 9), null);
  const settled = judging(new Date(at(8)).toISOString());
  assert.equal(overAt(settled, story, 7), null);
  // From the verdict on, not from when the judge began.
  assert.equal(overAt(settled, story, 9), 8);
  for (const verb of ["posted", "published", "submitted", "judged"])
    assert.equal(overAt(linkOf([2, verb]), story, 3), 2);
});

test("a line that is over stays for the time chosen", () => {
  const link = linkOf([0, "posted"]);
  const faded = (elapsed, ttl) => isFaded(link, about(), NOON + elapsed, ttl);
  assert.equal(faded(0, 0), true);
  assert.equal(faded(59_999, MINUTE), false);
  assert.equal(faded(MINUTE, MINUTE), true);
  assert.equal(faded(1e9, null), false);
  const held = linkOf([0, "claimed", until(5)]);
  assert.equal(isFaded(held, about(), NOON + MINUTE, 0), false);
});

test("nothing covers anything else, and nothing leaves the picture", () => {
  const sizes = [
    { width: 1000, height: 480 },
    { width: 740, height: 420 },
    { width: 1500, height: 780 },
  ];
  const stories = { busy, crowded, mixed };
  for (const count of [12, 16, 24, 32, 48, RUNS_APART]) {
    stories[`${count} Runs`] = withRuns(count);
    stories[`${count} Runs and more`] = withRuns(count, 8);
  }
  // Every kind has a stack, which is the most that there can be.
  const ends = ["json", "zip", "py", "md", "png"];
  for (const runs of [3, 16, 48])
    for (const count of [12, 16, 20]) {
      const names = numbered(
        count,
        (index) => `artifact-${index}.${ends[index % ends.length]}`,
      );
      stories[`${runs} Runs, ${count} Artifacts`] = storyOf(
        withArtifacts(runs, names),
      );
    }
  assert.equal(stacksOf(stories["48 Runs, 20 Artifacts"]).length, ends.length);
  for (const [name, story] of Object.entries(stories))
    for (const size of sizes)
      for (const long of [60, 230]) {
        const cast = castOf(story);
        const nameWidth = () => long;
        const { places, width, height } = layoutOf(cast, size, nameWidth);
        const told = `${name} ${size.width}×${size.height}, names of ${long}`;
        const areas = cast.figures.map((figure) => {
          const place = places.get(figure.id);
          assert.ok(place, `${told}: ${figure.id} has no place`);
          if (figure.members[0].kind === "artifact")
            assert.ok(place.room > 0, `${told}: ${figure.id} has no name`);
          const box = boxOf(figure, height, long);
          return { id: figure.id, ...areaOf(place, box, long) };
        });
        for (const [index, one] of areas.entries()) {
          assert.ok(
            one.x0 >= 0 && one.y0 >= 0 && one.x1 <= width && one.y1 <= height,
            `${told}: ${one.id} leaves the picture`,
          );
          for (const other of areas.slice(index + 1))
            assert.ok(
              !meet(one, other),
              `${told}: ${one.id} covers ${other.id}`,
            );
        }
      }
});

test("a figure keeps its place while others join", () => {
  const until = (offset) => {
    const shelf = busyTask(newWorld());
    const cast = castOf(storyOf(shelf));
    const later = shelf.candidates.slice(0, offset);
    return layoutOf(
      castOf(storyOf({ ...shelf, candidates: later })),
      { width: 1000, height: 480 },
      () => 80,
    ).places.get(cast.figures[0].id);
  };
  assert.deepEqual(until(1), until(4));
});

test("a link goes around the Task, never through it", () => {
  const box = { w: 30, h: 30, round: true, hub: false };
  const hub = { x: 400, y: 240, w: 76, h: 76, round: true, hub: true };
  const ends = [
    [
      { x: 200, y: 240 },
      { x: 600, y: 240 },
    ],
    [
      { x: 390, y: 60 },
      { x: 410, y: 420 },
    ],
  ];
  for (const [a, z] of ends)
    for (const slot of [0, 1, 2]) {
      const way = wayOf(slot, { ...a, ...box }, { ...z, ...box }, hub);
      for (const { x, y } of way)
        assert.ok(Math.hypot(x - hub.x, y - hub.y) > hub.w / 2, `${x} ${y}`);
      // It begins and ends beside the figures that it links.
      assert.ok(Math.hypot(way[0].x - a.x, way[0].y - a.y) < 30);
      const end = way.at(-1);
      assert.ok(Math.hypot(end.x - z.x, end.y - z.y) < 30);
    }
});

const SECOND = 1000;
const MINUTE = 60 * SECOND;
const reel = (given = {}) => ({
  from: 0,
  until: 60 * MINUTE,
  open: true,
  quietUntil: () => null,
  ...given,
});
const replay = (at, given = {}) => ({
  mode: "replay",
  speed: 1,
  at,
  playing: true,
  ...given,
});

test("an open Task is followed live; one that ended waits to be played", () => {
  assert.deepEqual(speeds, [1, 5, 15, 60]);
  assert.deepEqual(opening(reel()), { mode: "live", speed: 60 });
  const ended = reel({ open: false });
  assert.deepEqual(opening(ended), {
    mode: "replay",
    speed: 60,
    at: ended.until,
    playing: false,
  });
  // As slow as it can be while the whole Task takes two minutes at most.
  assert.deepEqual(
    [2, 3, 10, 30, 31, 60 * 24].map((length) => fittingSpeed(length * MINUTE)),
    [1, 5, 5, 15, 60, 60],
  );
});

test("the bar, the button and Live lead into the replay and out of it", () => {
  const live = { mode: "live", speed: 5 };
  const after = (state, action, given) =>
    playbackAfter(state, action, reel(given));
  const moved = after(live, { do: "seek", at: 5 * MINUTE });
  assert.deepEqual(moved, {
    mode: "replay",
    speed: 5,
    at: 5 * MINUTE,
    playing: false,
  });
  assert.equal(momentOf(live, reel()), 60 * MINUTE);
  // Dragging a running replay goes on from there; a landmark stands still.
  const running = replay(MINUTE);
  assert.equal(after(running, { do: "seek", at: 9 }).playing, true);
  assert.equal(after(running, { do: "halt", at: 9 }).playing, false);
  assert.equal(after(running, { do: "seek", at: -5 }).at, 0);
  assert.equal(after(running, { do: "seek", at: 1e12 }).at, 60 * MINUTE);

  const halted = after(live, { do: "toggle" });
  assert.deepEqual(
    [halted.mode, halted.at, halted.playing],
    ["replay", 60 * MINUTE, false],
  );
  assert.equal(after(moved, { do: "toggle" }).playing, true);
  assert.equal(after(running, { do: "toggle" }).playing, false);
  // Playing from the end starts over.
  const ended = replay(60 * MINUTE, { playing: false });
  assert.deepEqual(after(ended, { do: "toggle" }, { open: false }), replay(0));

  assert.deepEqual(after(running, { do: "speed", speed: 60 }), {
    ...running,
    speed: 60,
  });
  assert.deepEqual(after(running, { do: "live" }), { mode: "live", speed: 1 });
  assert.deepEqual(
    after(running, { do: "live" }, { open: false }),
    replay(60 * MINUTE, { playing: false }),
  );
});

test("time passes at the chosen speed, and arrives at the present", () => {
  const tick = (state, elapsed, given) =>
    playbackAfter(state, { do: "tick", elapsed }, reel(given));
  assert.equal(tick(replay(0), 16).at, 16);
  assert.equal(tick(replay(0, { speed: 60 }), 16).at, 960);
  // A tab that was hidden for an hour does not jump ahead.
  assert.equal(tick(replay(0), 60 * MINUTE).at, 100);
  const still = replay(5, { playing: false });
  assert.equal(tick(still, 16), still);
  const live = { mode: "live", speed: 1 };
  assert.equal(tick(live, 16), live);

  const last = replay(60 * MINUTE - 5);
  assert.deepEqual(tick(last, 16), { mode: "live", speed: 1 });
  assert.deepEqual(
    tick(last, 16, { open: false }),
    replay(60 * MINUTE, { playing: false }),
  );
});

test("a long silence is skipped up to just before the next event", () => {
  const next = 30 * MINUTE;
  const quiet = { quietUntil: () => next };
  const tick = (speed) =>
    playbackAfter(
      replay(0, { speed }),
      { do: "tick", elapsed: 16 },
      reel(quiet),
    ).at;
  assert.equal(tick(1), next - 800);
  assert.equal(tick(60), next - 60 * 800);
  // At this speed it takes less than three seconds to get there.
  const soon = playbackAfter(
    replay(0, { speed: 60 }),
    { do: "tick", elapsed: 16 },
    reel({ quietUntil: () => 2 * MINUTE }),
  );
  assert.equal(soon.at, 960);
});

test("the axis knows a place for each moment, and a moment for each place", () => {
  const stretches = stretchesOf(busy);
  const axis = axisOf(stretches, busy.from, busy.until, 900);
  assert.equal(axis.x(busy.from), 0);
  assert.ok(Math.abs(axis.x(busy.until) - 900) < 1e-6);
  let before = -1;
  for (let step = 0; step <= 200; step += 1) {
    const at = busy.from + ((busy.until - busy.from) * step) / 200;
    const x = axis.x(at);
    assert.ok(x > before, `${step}`);
    assert.ok(Math.abs(axis.at(x) - at) < 1, `${step}`);
    before = x;
  }
  assert.equal(axis.x(busy.from - MINUTE), 0);
  // The longest time, such as "11:00:15 AM", is 70 pixels wide.
  const ends = axis.marks.map(({ x, anchor }) =>
    anchor === "start" ? [x, x + 70] : [x - 35, x + 35],
  );
  assert.ok(ends.length > 5);
  for (const [index, [left]] of ends.entries())
    assert.ok(left >= (index === 0 ? 0 : ends[index - 1][1]), `${index}`);
  assert.ok(ends.at(-1)[1] <= 900);
});

test("a night of waiting takes little of the axis", () => {
  const HOUR = 60 * MINUTE;
  const stretches = [
    { from: 0, until: 10 * MINUTE },
    { from: 10 * HOUR, until: 10 * HOUR + 10 * MINUTE },
  ];
  const end = 10 * HOUR + 10 * MINUTE;
  const axis = axisOf(stretches, 0, end, 1000);
  assert.deepEqual(axis.folds, [{ from: 10 * MINUTE, until: 10 * HOUR }]);
  const [work, resumed] = [axis.x(10 * MINUTE), axis.x(10 * HOUR)];
  assert.ok(resumed - work < 80, `${resumed - work}`);
  // Both parts of the work are as long as each other.
  assert.ok(Math.abs(work - (1000 - resumed)) < 1);
  assert.ok(axis.marks.some(({ at }) => at === 10 * HOUR));

  assert.equal(quietUntil(stretches, 5 * MINUTE, end), null);
  assert.equal(quietUntil(stretches, HOUR, end), 10 * HOUR);
  assert.equal(quietUntil(stretches, end + 1, end + 5), end + 5);
});

test("each Run has a line of its own until there are too many", () => {
  const kinds = (story, folds) => {
    const count = {};
    for (const { kind } of rowsOf(story, new Map(folds)))
      count[kind] = (count[kind] ?? 0) + 1;
    return count;
  };
  assert.deepEqual(kinds(busy), {
    presence: 1,
    people: 1,
    runs: 1,
    run: 3,
    claims: 1,
    claim: 2,
    judge: 1,
  });
  // Too many to begin with, yet each of them is one click away.
  assert.deepEqual(kinds(crowded), {
    presence: 1,
    people: 1,
    runs: 1,
    claims: 1,
    judge: 1,
  });
  assert.deepEqual(kinds(crowded, [["runs", true]]), {
    presence: 1,
    people: 1,
    runs: 1,
    agent: 4,
    claims: 1,
    judge: 1,
  });
  const listed = rowsOf(crowded, new Map([["runs", true]]))
    .filter(({ kind }) => kind === "agent")
    .flatMap(({ nodes }) => nodes);
  assert.equal(listed.length, 243);
});

test("a person opens and closes the Agents and the claims", () => {
  const rows = (story, folds) => rowsOf(story, new Map(folds));
  const count = (list, kind) => list.filter((row) => row.kind === kind).length;
  assert.equal(count(rows(busy, [["runs", false]]), "run"), 0);
  assert.equal(count(rows(busy, [["claims", false]]), "claim"), 0);

  // More than eight Runs, and more than four claims, begin closed.
  const many = withRuns(9, 3);
  assert.equal(count(rows(many), "run"), 0);
  assert.equal(count(rows(many), "claim"), 0);
  const open = rows(many, [
    ["runs", true],
    ["claims", true],
  ]);
  // An Agent with one Run needs no line of its own.
  assert.equal(count(open, "agent"), 1);
  assert.equal(count(open, "run"), 9);
  assert.equal(count(open, "claim"), 5);
  const agent = open.find(({ kind }) => kind === "agent");
  const closed = rows(many, [
    ["runs", true],
    [agent.id, false],
  ]);
  assert.equal(count(closed, "run"), 9 - agent.nodes.length);
});

test("only what a Run did is a tool on its line", () => {
  const step = (kind, from, until) => ({ kind, from, until });
  assert.deepEqual(
    toolSpansOf({
      steps: [
        step("tool_call", 0, 10),
        step("coordination_call", 5, 12),
        step("notice_delivered", 14, 16),
        step("source_read", 20, 30),
        step("plan_update", 40, null),
      ],
    }),
    [
      { from: 0, until: 12 },
      { from: 20, until: 30 },
      { from: 40, until: null },
    ],
  );
});

test("bars and counts cover exactly the time that was worked", () => {
  const axis = axisOf([{ from: 0, until: 100 }], 0, 100, 100);
  const node = (...turns) => ({
    turns: turns.map(([from, until]) => ({ from, until })),
  });
  // The calls inside a turn are part of it.
  assert.deepEqual(workOf(node([0, 40], [10, 20], [30, null])), [
    { from: 0, until: null },
  ]);
  assert.deepEqual(workOf(node([0, 10], [20, 30])), [
    { from: 0, until: 10 },
    { from: 20, until: 30 },
  ]);
  const bars = (...spans) =>
    barsOf(
      spans.map(([from, until]) => ({ from, until })),
      axis,
      100,
      { y: 2, height: 6 },
    );
  assert.equal(bars([10, 20], [50, null]), "M10 2H20v6H10ZM50 2H100v6H50Z");
  assert.equal(bars([10, 20], [20, 30]), "M10 2H30v6H10Z");
  assert.equal(bars(), "");

  const density = densityOf(
    [
      { from: 0, until: null },
      { from: 10.5, until: 12 },
      { from: 40, until: 60 },
    ],
    axis,
    100,
  );
  assert.equal(density.length, 100);
  assert.deepEqual(
    [0, 10, 11, 12, 40, 59, 60, 99].map((index) => density[index]),
    [1, 1.5, 2, 1, 2, 2, 1, 1],
  );
});

test("marks keep their distance, and what matters most keeps its mark", () => {
  const axis = axisOf([{ from: 0, until: 100 }], 0, 100, 100);
  const events = [
    { at: 10, layer: "board" },
    { at: 11, layer: "board" },
    { at: 11, layer: "judgment" },
    { at: 50, layer: "board" },
    { at: 58, layer: "runs" },
  ];
  const paths = ticksOf(events, axis, 5);
  const marks = (layer) => paths.get(layer).match(/M/g).length;
  assert.deepEqual([...paths.keys()], ["judgment", "board"]);
  assert.equal(marks("judgment"), 1);
  assert.equal(marks("board"), 1);
});
