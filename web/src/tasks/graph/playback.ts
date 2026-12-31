/** How many seconds of the Task pass in one second. */
export const speeds = [1, 5, 15, 60] as const;
type Speed = (typeof speeds)[number];

/** Where someone stands: beside the Task as it goes on, or at a past moment. */
export type Playback = { speed: Speed } & (
  | { mode: "live" }
  | { mode: "replay"; at: number; playing: boolean }
);
/** What there is to look at. */
export type Reel = {
  from: number;
  /** The last moment: now, while the Task is open. */
  until: number;
  open: boolean;
  /** When the next thing happens, if nothing goes on at `at`. */
  quietUntil: (at: number) => number | null;
};
export type PlaybackAction =
  | { do: "seek"; at: number }
  /** Stand still at this moment. */
  | { do: "halt"; at: number }
  /** Play from here, or halt here. */
  | { do: "toggle" }
  | { do: "speed"; speed: Speed }
  | { do: "live" }
  /** So many milliseconds went by in front of the screen. */
  | { do: "tick"; elapsed: number };

/** An open Task is followed; one that ended is shown as it ended. */
export const opening = (reel: Reel): Playback => {
  const speed = fittingSpeed(reel.until - reel.from);
  return reel.open
    ? { mode: "live", speed }
    : { mode: "replay", at: reel.until, playing: false, speed };
};
/** The slowest speed at which the whole Task passes in two minutes. */
export const fittingSpeed = (length: number): Speed => {
  return speeds.find((speed) => length / speed <= 120_000) ?? 60;
};
/** The moment that is shown. */
export const momentOf = (playback: Playback, { from, until }: Reel): number => {
  return playback.mode === "live"
    ? until
    : Math.min(until, Math.max(from, playback.at));
};

/** A tab that was hidden does not make up for the time it stood still. */
const LONGEST_FRAME = 100;
/** Nobody waits longer than this in front of a picture that stands still. */
const PATIENCE = 3000;
/** How long before the next event a skipped stretch ends. */
const RUN_UP = 800;

export const playbackAfter = (
  state: Playback,
  action: PlaybackAction,
  reel: Reel,
): Playback => {
  const { speed } = state;
  const at = momentOf(state, reel);
  switch (action.do) {
    case "seek":
      return {
        mode: "replay",
        speed,
        at: Math.min(reel.until, Math.max(reel.from, action.at)),
        // Whoever drags the bar of a running replay lets it run on from there.
        playing: state.mode === "replay" && state.playing,
      };
    case "halt":
      return {
        mode: "replay",
        speed,
        at: Math.min(reel.until, Math.max(reel.from, action.at)),
        playing: false,
      };
    case "toggle":
      if (state.mode === "replay" && state.playing)
        return { mode: "replay", speed, at, playing: false };
      if (state.mode === "live" && reel.open)
        return { mode: "replay", speed, at, playing: false };
      return {
        mode: "replay",
        speed,
        // There is nothing left to play at the end.
        at: at >= reel.until ? reel.from : at,
        playing: true,
      };
    case "speed":
      return { ...state, speed: action.speed };
    case "live":
      return reel.open
        ? { mode: "live", speed }
        : { mode: "replay", speed, at: reel.until, playing: false };
    case "tick": {
      if (state.mode === "live" || !state.playing) return state;
      let next = at + Math.min(action.elapsed, LONGEST_FRAME) * speed;
      const quiet = reel.quietUntil(at);
      if (quiet !== null && quiet - at > PATIENCE * speed)
        next = Math.max(next, quiet - RUN_UP * speed);
      if (next < reel.until)
        return { mode: "replay", speed, at: next, playing: true };
      return reel.open
        ? { mode: "live", speed }
        : { mode: "replay", speed, at: reel.until, playing: false };
    }
  }
};
